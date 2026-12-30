use ::nostr::{
    event::EventId,
    nips::nip19::{FromBech32, Nip19Profile},
    types::RelayUrl,
};
use bcr_common::{
    cashu::ProofsMethods as CashuProofsMethods,
    core_tests,
    ecash::{self, ProofsMethods},
    wire::{
        clowder as wire_clowder,
        common::{self as wire_common, ProtestOutcome},
    },
};
use bcr_wallet_core::{
    contact::Contact,
    event::{ContactPaymentRequestPayload, PaymentRequestActionKind, PaymentRequestActionPayload},
    name::Name,
    types::{
        ClowderBeta, ForeignMintProofReason, PaymentRequestDirection, PaymentRequestState,
        PaymentRequestTransitionOutcome, PaymentResultCallback, TimeRange, TransactionFees,
        WalletBeta,
    },
};
use bcr_wallet_persistence::PocketRepository;
use bcr_wallet_persistence::{
    MigrationJournalRepository, MockContactStoreApi, MockMigrationJournalRepository,
    MockNostrRepository, MockPaymentRequestStoreApi, MockTransactionRepository,
    test_utils::tests::{test_other_pub_key, test_pub_key, zero_seed},
};
use bcr_wallet_transport::{
    NostrEventChannel, TransportApi,
    error::{Error as TransportError, Result as TransportResult},
};
use bitcoin::base64::{Engine, engine::general_purpose::STANDARD};
use secp256k1::SECP256K1;
use std::str::FromStr;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;
use crate::wallet::pockets::{PocketFactory, PocketSlot, PocketSlots};
use crate::{
    external::mint::{HttpClientExt, MockClowderMintConnector},
    pocket::{
        test_utils::tests::{
            MockUnitPocket, mock_commitment_result, setup_attestation_mock, test_kinfos,
        },
        unit::{MeltProtestResult, ProtestResult},
    },
    types::WalletConfig,
    wallet::{
        api::WalletApi,
        test_utils::tests::{MockConsumer, MockTransport},
        types::WalletPaymentType,
    },
};

const NODE_ID_1: &str = "bitcrt03205b8dec12bc9e879f5b517aa32192a2550e88adcee3e54ec2c7294802568fef";
const NODE_ID_2: &str = "bitcrt0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

fn node_id(value: &str) -> NodeId {
    value.parse().expect("valid node id")
}

fn name(value: &str) -> Name {
    Name::from_str(value).expect("valid name")
}

fn test_contact() -> Contact {
    Contact {
        id: Uuid::new_v4(),
        node_id: Some(node_id(NODE_ID_1)),
        email: None,
        name: Some(name("Minka")),
        company: None,
        nostr_relays: vec![],
    }
}

fn payment_request_with(
    id: Uuid,
    direction: PaymentRequestDirection,
    state: PaymentRequestState,
) -> PaymentRequest {
    PaymentRequest {
        id,
        node_id: Some(node_id(NODE_ID_1)),
        amount: Amount::from(42),
        unit: CurrencyUnit::Sat,
        description: Some("payment request memo".to_string()),
        deadline: Some(999),
        created_at: 123,
        state,
        direction,
        history: Vec::new(),
        tombstone: false,
    }
}

fn test_keyset_and_proofs(
    amounts: &[Amount],
) -> (
    ecash::KeySetInfo,
    bcr_common::ecash::MintKeySet,
    Vec<cashu::Proof>,
) {
    let (info, keyset) = core_tests::generate_random_ecash_keyset();
    let proofs = core_tests::generate_random_ecash_proofs(&keyset, amounts);
    (ecash::KeySetInfo::from(info), keyset, proofs)
}

struct MockWalletCtx {
    pub client: MockClowderMintConnector,
    pub tx_repo: MockTransactionRepository,
    pub pocket: MockUnitPocket,
    pub journal: MockMigrationJournalRepository,
    pub nostr_repo: MockNostrRepository,
    pub contact_repo: MockContactStoreApi,
    pub payment_request_repo: MockPaymentRequestStoreApi,
    pub nostr_transport: MockTransport,
    pub nostr_event_channel: NostrEventChannel,
    pub nostr_consumer: MockConsumer,
    pub events: crate::events::EventBus,
    pub stall_catch_up: bool,
}

fn wallet_ctx() -> MockWalletCtx {
    let client = MockClowderMintConnector::new();
    MockWalletCtx {
        client,
        tx_repo: MockTransactionRepository::new(),
        pocket: MockUnitPocket::new(),
        journal: MockMigrationJournalRepository::new(),
        nostr_repo: MockNostrRepository::new(),
        contact_repo: MockContactStoreApi::new(),
        payment_request_repo: MockPaymentRequestStoreApi::new(),
        nostr_transport: MockTransport::new(),
        nostr_event_channel: NostrEventChannel::new(),
        nostr_consumer: MockConsumer::new(),
        events: Default::default(),
        stall_catch_up: false,
    }
}

async fn wallet(mut ctx: MockWalletCtx) -> Arc<RwLock<Wallet>> {
    let pocket = std::mem::replace(&mut ctx.pocket, MockUnitPocket::new());
    wallet_with_pocket(ctx, Box::new(pocket)).await
}

async fn wallet_with_pocket(
    mut ctx: MockWalletCtx,
    pocket: Box<dyn UnitPocketApi>,
) -> Arc<RwLock<Wallet>> {
    ctx.nostr_repo
        .expect_claim_push_event()
        .returning(|_| Ok(PushClaimState::Claimed(Uuid::new_v4())));
    ctx.nostr_repo
        .expect_complete_push_claim()
        .returning(|_, _| Ok(()));
    ctx.nostr_repo
        .expect_release_push_claim()
        .returning(|_, _| Ok(()));
    let transport: Arc<dyn TransportApi> = if ctx.stall_catch_up {
        Arc::new(StallCatchUp(ctx.nostr_transport))
    } else {
        Arc::new(ctx.nostr_transport)
    };
    let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(ctx.client);
    let mut beta_mock = crate::external::mint::MockClowderMintConnector::new();
    beta_mock.expect_get_alpha_status().returning(|_| {
        Ok(bcr_common::wire::clowder::AlphaStateResponse {
            state: bcr_common::wire::clowder::SimpleAlphaState::Online(0),
        })
    });
    beta_mock.expect_get_alpha_substitute().returning(|_| {
        Err(bcr_common::client::mint::Error::Internal(
            "no substitute".to_string(),
        ))
    });
    let beta_url = url::Url::parse("https://beta.test").unwrap();
    let betas: Vec<(WalletBeta, Arc<dyn ClowderMintConnector>)> = vec![(
        WalletBeta {
            url: beta_url,
            clowder_id: Some(test_pub_key()),
        },
        Arc::new(beta_mock),
    )];

    Wallet::new(
        bitcoin::Network::Testnet,
        arc_client,
        HashMap::new(),
        Arc::new(ctx.tx_repo),
        Arc::new(ctx.contact_repo),
        Arc::new(ctx.payment_request_repo),
        sat_pockets(pocket, Arc::new(ctx.journal)),
        unused_pocket_factory(),
        "wallet-1".to_owned(),
        "w-1".to_owned(),
        test_pub_key(),
        test_pub_key(),
        betas,
        Arc::new(|url| Arc::new(HttpClientExt::new(url, Default::default()))),
        time::Duration::seconds(60),
        transport,
        ctx.nostr_event_channel,
        Arc::new(ctx.nostr_repo),
        Arc::new(ctx.nostr_consumer),
        ctx.events,
    )
    .await
}

fn beta_id(n: u8) -> secp256k1::PublicKey {
    let sk = secp256k1::SecretKey::from_slice(&[n; 32]).expect("valid secret key");
    secp256k1::PublicKey::from_secret_key(SECP256K1, &sk)
}

fn test_beta(url: &url::Url, n: u8) -> WalletBeta {
    WalletBeta {
        url: url.clone(),
        clowder_id: Some(beta_id(n)),
    }
}

pub(super) fn unused_pocket_factory() -> Arc<PocketFactory> {
    Arc::new(|_, _| panic!("unexpected creation of a new pocket"))
}

pub(super) fn sat_pockets(
    pocket: Box<dyn UnitPocketApi>,
    journal: Arc<dyn MigrationJournalRepository>,
) -> Pockets {
    let slot = PocketSlot { pocket, journal };
    Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([(CurrencyUnit::Sat, slot)]),
    )
}

fn maintenance_test_slot(pocket: MockUnitPocket) -> PocketSlot {
    PocketSlot {
        pocket: Box::new(pocket),
        journal: Arc::new(MockMigrationJournalRepository::new()),
    }
}

fn balance_test_slot(debit: u64, credit: u64, entries: Vec<MigrationJournalEntry>) -> PocketSlot {
    let mut pocket = MockUnitPocket::new();
    pocket.expect_balance().times(1).returning(move |_| {
        Ok(crate::pocket::PocketBalance {
            debit: Amount::from(debit),
            credit: Amount::from(credit),
        })
    });
    let entries: HashMap<_, _> = entries
        .into_iter()
        .map(|entry| (entry.proof.y().unwrap(), entry))
        .collect();
    let mut journal = MockMigrationJournalRepository::new();
    journal
        .expect_load()
        .times(1)
        .returning(move || Ok(entries.clone()));
    PocketSlot {
        pocket: Box::new(pocket),
        journal: Arc::new(journal),
    }
}

pub(crate) fn test_keyset(
    unit: CurrencyUnit,
    seed: [u8; 32],
    final_expiry: Option<u64>,
) -> (KeySetInfo, ecash::MintKeySet) {
    let (template, _) = core_tests::generate_random_ecash_keyset();
    let keyset = cashu::MintKeySet::generate_from_seed(
        SECP256K1,
        &seed,
        &[1, 2, 4, 8, 16, 32],
        unit.clone(),
        template.derivation_path,
        0,
        final_expiry,
        cashu::nut02::KeySetVersion::Version01,
    );
    let info = KeySetInfo {
        id: keyset.id.into(),
        unit: unit.try_into().unwrap(),
        active: true,
        input_fee_ppk: 0,
        final_expiry,
    };
    (info, keyset.try_into().unwrap())
}

fn balance_test_journal_entry(
    unit: CurrencyUnit,
    seed: [u8; 32],
    amount: u64,
    final_expiry: Option<u64>,
) -> (KeySetInfo, MigrationJournalEntry) {
    let (info, keyset) = test_keyset(unit, seed, final_expiry);
    let proof =
        core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(amount)]).remove(0);
    let entry = MigrationJournalEntry {
        header: MigrationJournalHeader {
            substitute_url: "https://substitute.test".parse().unwrap(),
            substitute_clowder_id: test_other_pub_key(),
            alpha_id: test_pub_key(),
            evidence_digest: [0; 32],
        },
        proof,
        exchange_key: cashu::SecretKey::generate(),
        state: MigrationJournalState::Pending,
    };
    (info, entry)
}

async fn wallet_with_betas(
    w: Arc<RwLock<Wallet>>,
    betas: Vec<(WalletBeta, Arc<dyn ClowderMintConnector>)>,
) -> Arc<RwLock<Wallet>> {
    w.write().await.betas = betas;
    w
}

fn reclaimable_tx(amount: Amount) -> Transaction {
    Transaction {
        id: Uuid::new_v4(),
        mint_url: cashu::MintUrl::from_str("https://mint.example").unwrap(),
        direction: TransactionDirection::Outgoing,
        fees: TransactionFees::default(),
        amount,
        memo: None,
        payment_type: PaymentType::Token,
        status: TransactionStatus::Pending,
        tstamp: 123,
        unit: CurrencyUnit::Sat,
        ys: vec![],
        quote_id: None,
        payment_request_id: None,
        btc_tx_id: None,
        nostr_event_id: None,
        contact_node_id: None,
        linked_txs: vec![],
    }
}

fn only_stored(
    tx: Transaction,
) -> impl Fn(Uuid) -> std::result::Result<Transaction, bcr_wallet_persistence::error::Error> {
    move |id| {
        if id == tx.id {
            Ok(tx.clone())
        } else {
            Err(bcr_wallet_persistence::error::Error::TransactionNotFound(
                id,
            ))
        }
    }
}

fn tx_with(
    n: u64,
    timestamp: u64,
    amount: u64,
    direction: TransactionDirection,
    ptype: PaymentType,
    status: TransactionStatus,
) -> Transaction {
    Transaction {
        id: Uuid::new_v4(),
        mint_url: cashu::MintUrl::from_str("https://mint.example").unwrap(),
        direction,
        fees: TransactionFees::default(),
        amount: Amount::from(amount),
        memo: None,
        status,
        payment_type: ptype,
        tstamp: timestamp,
        unit: CurrencyUnit::Sat,
        ys: vec![test_cashu_pubkey(n)],
        quote_id: None,
        payment_request_id: None,
        btc_tx_id: None,
        nostr_event_id: None,
        contact_node_id: None,
        linked_txs: vec![],
    }
}

fn test_cashu_pubkey(n: u64) -> cashu::PublicKey {
    let mut sk_bytes = [1u8; 32];
    sk_bytes[24..].copy_from_slice(&(n + 1).to_be_bytes());
    let sk = secp256k1::SecretKey::from_slice(&sk_bytes).unwrap();
    let pk = secp256k1::PublicKey::from_secret_key(SECP256K1, &sk);
    cashu::PublicKey::from_slice(&pk.serialize()).unwrap()
}

fn sample_txs() -> Vec<Transaction> {
    vec![
        tx_with(
            1,
            100,
            50,
            TransactionDirection::Incoming,
            PaymentType::Token,
            TransactionStatus::Settled,
        ),
        tx_with(
            2,
            100,
            20,
            TransactionDirection::Outgoing,
            PaymentType::Token,
            TransactionStatus::Pending,
        ),
        tx_with(
            3,
            200,
            20,
            TransactionDirection::Incoming,
            PaymentType::PaymentRequest,
            TransactionStatus::Settled,
        ),
        tx_with(
            4,
            300,
            80,
            TransactionDirection::Outgoing,
            PaymentType::PaymentRequest,
            TransactionStatus::Canceled,
        ),
        tx_with(
            5,
            300,
            10,
            TransactionDirection::Incoming,
            PaymentType::Token,
            TransactionStatus::Pending,
        ),
        tx_with(
            6,
            400,
            80,
            TransactionDirection::Outgoing,
            PaymentType::Token,
            TransactionStatus::Settled,
        ),
    ]
}

fn sort_expected(mut txs: Vec<Transaction>, sort: TransactionSort) -> Vec<Transaction> {
    match sort {
        TransactionSort::TimeAsc => {
            txs.sort_by(|a, b| a.tstamp.cmp(&b.tstamp).then_with(|| a.id.cmp(&b.id)));
        }
        TransactionSort::TimeDesc => {
            txs.sort_by(|a, b| b.tstamp.cmp(&a.tstamp).then_with(|| b.id.cmp(&a.id)));
        }
        TransactionSort::AmountAsc => {
            txs.sort_by(|a, b| a.amount.cmp(&b.amount).then_with(|| a.id.cmp(&b.id)));
        }
        TransactionSort::AmountDesc => {
            txs.sort_by(|a, b| b.amount.cmp(&a.amount).then_with(|| b.id.cmp(&a.id)));
        }
    }

    txs
}

fn expect_list_txs_by_time(
    repo: &mut MockTransactionRepository,
    txs: Vec<Transaction>,
    times: usize,
) {
    repo.expect_list_txs_by_time().times(times).returning(
        move |descending, after, filters, limit| {
            let sort = if descending {
                TransactionSort::TimeDesc
            } else {
                TransactionSort::TimeAsc
            };
            let matching = txs.iter().filter(|tx| filters.matches_tx(tx)).cloned();
            let mut res = sort_expected(matching.collect(), sort);
            if let Some((tstamp, id)) = after {
                let cursor = if descending {
                    TransactionCursor::TimeDesc { tstamp, id }
                } else {
                    TransactionCursor::TimeAsc { tstamp, id }
                };
                res.retain(|tx| cursor.tx_is_after(tx));
            }
            res.truncate(limit);
            Ok(res)
        },
    );
}

fn tx_ids(txs: &[Transaction]) -> Vec<Uuid> {
    txs.iter().map(|tx| tx.id).collect()
}

#[tokio::test]
async fn test_config_builds_expected_config() {
    let mut ctx = wallet_ctx();

    ctx.nostr_transport
        .expect_relays()
        .return_const(vec![RelayUrl::from_str("wss://test.example.com").unwrap()]);

    ctx.client
        .expect_mint_url()
        .times(1)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    let wlt = wallet(ctx).await;
    let cfg = wlt.read().await.config().expect("config works");

    assert_eq!(cfg.wallet_id, "w-1");
    assert_eq!(cfg.name, "wallet-1");
    assert_eq!(cfg.network, bitcoin::Network::Testnet);
    assert_eq!(cfg.unit, CurrencyUnit::Sat);
    assert_eq!(cfg.mint.to_string(), "https://mint.example/");
    assert_eq!(cfg.pub_key, test_pub_key());
    assert_eq!(cfg.clowder_id, test_pub_key());
    assert_eq!(cfg.betas.len(), 1);
}

#[tokio::test]
async fn test_check_received_payment_request_unknown_reports_none() {
    let mut ctx = wallet_ctx();
    let pid = Uuid::new_v4();
    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(|_| Ok(None));
    let wlt = wallet(ctx).await;

    let results = Arc::new(std::sync::Mutex::new(Vec::new()));
    let results_cb = results.clone();
    let callback: PaymentResultCallback = Arc::new(move |r| results_cb.lock().unwrap().push(r));

    wlt.read()
        .await
        .check_received_payment(
            std::time::Duration::from_secs(1),
            pid,
            CancellationToken::new(),
            callback,
        )
        .await
        .unwrap();

    assert_eq!(*results.lock().unwrap(), vec![None]);
}

#[tokio::test]
async fn test_check_received_payment_wakes_when_request_is_marked_paid() {
    let mut ctx = wallet_ctx();
    let pid = Uuid::new_v4();
    let tx_id = Uuid::new_v4();
    let (pending_read_tx, pending_read_rx) = tokio::sync::oneshot::channel();
    let mut seq = mockall::Sequence::new();
    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .in_sequence(&mut seq)
        .return_once(move |id| {
            pending_read_tx.send(()).expect("test receiver still alive");
            Ok(Some(payment_request_with(
                id,
                PaymentRequestDirection::Outgoing,
                PaymentRequestState::Pending,
            )))
        });
    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .in_sequence(&mut seq)
        .returning(move |id| {
            Ok(Some(payment_request_with(
                id,
                PaymentRequestDirection::Outgoing,
                PaymentRequestState::Paid { tx_id },
            )))
        });
    ctx.pocket.expect_receive_proofs().never();
    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .times(1)
        .returning(|_, _| Ok(PaymentRequestTransitionOutcome::Applied));
    let wlt = wallet(ctx).await;

    let results = Arc::new(std::sync::Mutex::new(Vec::new()));
    let results_cb = results.clone();
    let callback: PaymentResultCallback = Arc::new(move |r| results_cb.lock().unwrap().push(r));

    let waiter = wlt.clone();
    let check = tokio::spawn(async move {
        waiter
            .read()
            .await
            .check_received_payment(
                std::time::Duration::from_secs(5),
                pid,
                CancellationToken::new(),
                callback,
            )
            .await
    });
    pending_read_rx.await.unwrap();
    wlt.read()
        .await
        .mark_payment_request_as_paid(
            pid,
            tx_id,
            node_id(NODE_ID_1),
            PaymentRequestActionOrigin::Local,
        )
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_millis(100), check)
        .await
        .expect("waiter should wake on the paid transition, not on a timer")
        .unwrap()
        .unwrap();
    assert_eq!(*results.lock().unwrap(), vec![Some(tx_id)]);
}

#[tokio::test]
async fn test_list_txs() {
    let mut ctx = wallet_ctx();
    ctx.tx_repo
        .expect_list_txs_by_time()
        .times(1)
        .returning(|_, _, _, _| Ok(vec![]));
    let wlt = wallet(ctx).await;

    let res = wlt
        .read()
        .await
        .list_txs(
            TransactionFilters::default(),
            TransactionSort::default(),
            5,
            None,
        )
        .await
        .unwrap();
    assert!(res.txs.is_empty());
    assert!(res.next_cursor.is_none());
}

#[tokio::test]
async fn test_is_wallet_mint_offline_majority_true() {
    let ctx = wallet_ctx();
    let mut wlt = wallet(ctx).await;

    let b1 = url::Url::from_str("https://b1.example").unwrap();
    let b2 = url::Url::from_str("https://b2.example").unwrap();
    let b3 = url::Url::from_str("https://b3.example").unwrap();

    let mut m1 = MockClowderMintConnector::new();
    let mut m2 = MockClowderMintConnector::new();
    let mut m3 = MockClowderMintConnector::new();

    m1.expect_get_alpha_status().returning(|_pk| {
        Ok(wire_clowder::AlphaStateResponse {
            state: wire_clowder::SimpleAlphaState::Offline(0),
        })
    });
    m2.expect_get_alpha_status().returning(|_pk| {
        Ok(wire_clowder::AlphaStateResponse {
            state: wire_clowder::SimpleAlphaState::Offline(0),
        })
    });
    m3.expect_get_alpha_status().returning(|_pk| {
        Ok(wire_clowder::AlphaStateResponse {
            state: wire_clowder::SimpleAlphaState::Online(0),
        })
    });

    wlt = wallet_with_betas(
        wlt,
        vec![
            (test_beta(&b1, 1), Arc::new(m1)),
            (test_beta(&b2, 2), Arc::new(m2)),
            (test_beta(&b3, 3), Arc::new(m3)),
        ],
    )
    .await;

    let res = wlt.read().await.is_wallet_mint_offline().await.unwrap();
    assert!(res);
}

#[tokio::test]
async fn test_is_wallet_mint_rabid_majority_false() {
    let ctx = wallet_ctx();
    let mut wlt = wallet(ctx).await;

    let b1 = url::Url::from_str("https://b1.example").unwrap();
    let b2 = url::Url::from_str("https://b2.example").unwrap();

    let mut m1 = MockClowderMintConnector::new();
    let mut m2 = MockClowderMintConnector::new();

    m1.expect_get_alpha_status().returning(|_pk| {
        Ok(wire_clowder::AlphaStateResponse {
            state: wire_clowder::SimpleAlphaState::Rabid("rabid".to_string()),
        })
    });
    m2.expect_get_alpha_status().returning(|_pk| {
        Ok(wire_clowder::AlphaStateResponse {
            state: wire_clowder::SimpleAlphaState::Online(0),
        })
    });

    wlt = wallet_with_betas(
        wlt,
        vec![
            (test_beta(&b1, 1), Arc::new(m1)),
            (test_beta(&b2, 2), Arc::new(m2)),
        ],
    )
    .await;

    let res = wlt.read().await.is_wallet_mint_rabid().await.unwrap();
    assert!(!res);
}

#[tokio::test]
async fn test_mint_substitute_returns_some_on_majority_vote() {
    let ctx = wallet_ctx();
    let mut wlt = wallet(ctx).await;

    let b1 = url::Url::from_str("https://b1.example").unwrap();
    let b2 = url::Url::from_str("https://b2.example").unwrap();
    let b3 = url::Url::from_str("https://b3.example").unwrap();

    let substitute = url::Url::from_str("https://sub.example").unwrap();
    let other = url::Url::from_str("https://other.example").unwrap();

    let mut m1 = MockClowderMintConnector::new();
    let mut m2 = MockClowderMintConnector::new();
    let mut m3 = MockClowderMintConnector::new();

    m1.expect_get_alpha_substitute().returning({
        let substitute = substitute.clone();
        move |_pk| {
            Ok(wire_clowder::ConnectedMintResponse {
                mint: substitute.clone(),
                clowder: url::Url::from_str("https://clowder.example").unwrap(),
                node_id: beta_id(10),
            })
        }
    });
    m2.expect_get_alpha_substitute().returning({
        let substitute = substitute.clone();
        move |_pk| {
            Ok(wire_clowder::ConnectedMintResponse {
                mint: substitute.clone(),
                clowder: url::Url::from_str("https://clowder.example").unwrap(),
                node_id: beta_id(10),
            })
        }
    });
    m3.expect_get_alpha_substitute().returning({
        let other = other.clone();
        move |_pk| {
            Ok(wire_clowder::ConnectedMintResponse {
                mint: other.clone(),
                clowder: url::Url::from_str("https://clowder.example").unwrap(),
                node_id: beta_id(11),
            })
        }
    });

    wlt = wallet_with_betas(
        wlt,
        vec![
            (test_beta(&b1, 1), Arc::new(m1)),
            (test_beta(&b2, 2), Arc::new(m2)),
            (test_beta(&b3, 3), Arc::new(m3)),
        ],
    )
    .await;

    let res = wlt.read().await.mint_substitute().await.unwrap();
    assert_eq!(res.map(|s| s.mint), Some(substitute));
}

fn status_beta(state: wire_clowder::SimpleAlphaState) -> Arc<dyn ClowderMintConnector> {
    let mut m = MockClowderMintConnector::new();
    m.expect_get_alpha_status().returning(move |_| {
        Ok(wire_clowder::AlphaStateResponse {
            state: state.clone(),
        })
    });
    Arc::new(m)
}

fn substitute_beta(mint: &str, node_id: secp256k1::PublicKey) -> Arc<dyn ClowderMintConnector> {
    let mint = url::Url::from_str(mint).unwrap();
    let mut m = MockClowderMintConnector::new();
    m.expect_get_alpha_substitute().returning(move |_| {
        Ok(wire_clowder::ConnectedMintResponse {
            mint: mint.clone(),
            clowder: url::Url::from_str("https://clowder.example").unwrap(),
            node_id,
        })
    });
    Arc::new(m)
}

#[tokio::test]
async fn rabid_quorum_counts_one_node_id_under_two_urls_once() {
    let wlt = wallet(wallet_ctx()).await;
    let rabid = status_beta(wire_clowder::SimpleAlphaState::Rabid("rabid".to_string()));
    let online = status_beta(wire_clowder::SimpleAlphaState::Online(0));
    let url = |s: &str| url::Url::from_str(s).unwrap();
    let wlt = wallet_with_betas(
        wlt,
        vec![
            (test_beta(&url("https://old.example"), 1), rabid.clone()),
            (test_beta(&url("https://new.example"), 1), rabid),
            (test_beta(&url("https://other.example"), 2), online),
        ],
    )
    .await;

    assert!(!wlt.read().await.is_wallet_mint_rabid().await.unwrap());
}

#[tokio::test]
async fn quorum_keeps_unidentified_beta_in_denominator() {
    let wlt = wallet(wallet_ctx()).await;
    let rabid = status_beta(wire_clowder::SimpleAlphaState::Rabid("rabid".to_string()));
    let unidentified = WalletBeta {
        url: url::Url::from_str("https://unknown.example").unwrap(),
        clowder_id: None,
    };
    let known = url::Url::from_str("https://known.example").unwrap();
    let wlt = wallet_with_betas(
        wlt,
        vec![
            (test_beta(&known, 1), rabid),
            (
                unidentified,
                status_beta(wire_clowder::SimpleAlphaState::Online(0)),
            ),
        ],
    )
    .await;

    assert!(!wlt.read().await.is_wallet_mint_rabid().await.unwrap());
}

#[tokio::test]
async fn mint_substitute_needs_a_majority_on_node_id_and_url() {
    let wlt = wallet(wallet_ctx()).await;
    let url = |s: &str| url::Url::from_str(s).unwrap();
    let wlt = wallet_with_betas(
        wlt,
        vec![
            (
                test_beta(&url("https://b1.example"), 1),
                substitute_beta("https://sub-a.example", beta_id(10)),
            ),
            (
                test_beta(&url("https://b2.example"), 2),
                substitute_beta("https://sub-b.example", beta_id(10)),
            ),
            (
                test_beta(&url("https://b3.example"), 3),
                substitute_beta("https://other.example", beta_id(11)),
            ),
        ],
    )
    .await;

    assert!(wlt.read().await.mint_substitute().await.unwrap().is_none());
}

#[tokio::test]
async fn substitute_beta_selected_by_node_id_after_url_change() {
    let mut ctx = wallet_ctx();
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://wallet-mint.test").unwrap());
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.client.expect_post_clowder_path().returning(|mint| {
        Ok(wire_clowder::ConnectedMintsResponse {
            mints: vec![
                wire_clowder::ConnectedMintResponse {
                    mint,
                    clowder: url::Url::from_str("https://clowder.example").unwrap(),
                    node_id: beta_id(20),
                },
                wire_clowder::ConnectedMintResponse {
                    mint: url::Url::from_str("https://moved-beta.test").unwrap(),
                    clowder: url::Url::from_str("https://clowder.example").unwrap(),
                    node_id: beta_id(1),
                },
                wire_clowder::ConnectedMintResponse {
                    mint: url::Url::from_str("https://wallet-mint.test").unwrap(),
                    clowder: url::Url::from_str("https://clowder.example").unwrap(),
                    node_id: test_pub_key(),
                },
            ],
        })
    });
    let mut beta = MockClowderMintConnector::new();
    beta.expect_get_alpha_keysets()
        .times(1)
        .withf(|alpha_id| *alpha_id == beta_id(20))
        .returning(|_| Ok(vec![]));
    let stored = url::Url::from_str("https://stored-beta.test").unwrap();
    let wlt = wallet_with_betas(
        wallet(ctx).await,
        vec![(test_beta(&stored, 1), Arc::new(beta))],
    )
    .await;

    let alpha = url::Url::from_str("https://alpha.test").unwrap();
    let (path, _) = wlt
        .read()
        .await
        .get_clowder_path_and_keysets_info(alpha)
        .await
        .unwrap();
    assert!(path.is_some());
}

#[tokio::test]
async fn unidentified_beta_serves_as_substitute_by_url() {
    let mut ctx = wallet_ctx();
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://wallet-mint.test").unwrap());
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.client.expect_post_clowder_path().returning(|mint| {
        Ok(wire_clowder::ConnectedMintsResponse {
            mints: vec![
                wire_clowder::ConnectedMintResponse {
                    mint,
                    clowder: url::Url::from_str("https://clowder.example").unwrap(),
                    node_id: beta_id(20),
                },
                wire_clowder::ConnectedMintResponse {
                    mint: url::Url::from_str("https://moved-beta.test").unwrap(),
                    clowder: url::Url::from_str("https://clowder.example").unwrap(),
                    node_id: beta_id(1),
                },
                wire_clowder::ConnectedMintResponse {
                    mint: url::Url::from_str("https://wallet-mint.test").unwrap(),
                    clowder: url::Url::from_str("https://clowder.example").unwrap(),
                    node_id: test_pub_key(),
                },
            ],
        })
    });
    let mut beta = MockClowderMintConnector::new();
    beta.expect_get_alpha_keysets()
        .times(1)
        .withf(|alpha_id| *alpha_id == beta_id(20))
        .returning(|_| Ok(vec![]));
    let stored = url::Url::from_str("https://moved-beta.test").unwrap();
    let wlt = wallet_with_betas(
        wallet(ctx).await,
        vec![(beta_without_id(&stored), Arc::new(beta))],
    )
    .await;

    let alpha = url::Url::from_str("https://alpha.test").unwrap();
    let (path, _) = wlt
        .read()
        .await
        .get_clowder_path_and_keysets_info(alpha)
        .await
        .unwrap();
    assert!(path.is_some());
}

#[tokio::test]
async fn test_mint_substitute_majority_survives_a_dead_beta() {
    let ctx = wallet_ctx();
    let wlt = wallet(ctx).await;
    let substitute = url::Url::from_str("https://sub.example").unwrap();

    let mut betas = Vec::new();
    for (i, up) in [true, false, true].into_iter().enumerate() {
        let mut m = MockClowderMintConnector::new();
        let substitute = substitute.clone();
        m.expect_get_alpha_substitute().returning(move |_pk| {
            if up {
                Ok(wire_clowder::ConnectedMintResponse {
                    mint: substitute.clone(),
                    clowder: url::Url::from_str("https://clowder.example").unwrap(),
                    node_id: test_pub_key(),
                })
            } else {
                Err(bcr_common::client::mint::Error::Internal(
                    "beta down".into(),
                ))
            }
        });
        let url = url::Url::from_str(&format!("https://b{i}.example")).unwrap();
        betas.push((
            test_beta(&url, i as u8 + 1),
            Arc::new(m) as Arc<dyn ClowderMintConnector>,
        ));
    }
    let wlt = wallet_with_betas(wlt, betas).await;

    let res = wlt.read().await.mint_substitute().await.unwrap();
    assert_eq!(res.map(|r| r.mint), Some(substitute));
}

#[tokio::test]
async fn test_offline_pay_by_token_errors_if_no_substitute() {
    let ctx = wallet_ctx();
    let wlt = wallet(ctx).await;
    {
        let mut guard = wlt.write().await;
        guard.betas.clear();
    }

    let err = wlt
        .read()
        .await
        .offline_pay_by_token(
            Uuid::new_v4(),
            CurrencyUnit::Sat,
            TransactionFees::default(),
            None,
            123,
        )
        .await
        .unwrap_err();

    match err {
        Error::NoSubstitute => {}
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_pay_token_stores_tx_and_returns_token() {
    let mut ctx = wallet_ctx();

    let pid = Uuid::new_v4();

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_mint_url()
        .times(2) // token creation + tx mint_url
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    ctx.pocket
        .expect_send_proofs()
        .times(1)
        .returning(|_rid, _infos, _client, _safe| Ok(Default::default()));

    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .returning(|_tx| Ok((Uuid::new_v4(), true)));

    let wlt = wallet(ctx).await;
    wlt.read().await.current_payments.insert(
        pid,
        PayReference {
            request_id: pid,
            unit: CurrencyUnit::Sat,
            fees: TransactionFees::default(),
            ptype: WalletPaymentType::Token,
            memo: Some("memo".to_string()),
        },
    );

    let (_txid, token) = wlt.read().await.pay(pid, 123).await.unwrap();

    assert!(token.is_some());
}

#[tokio::test]
async fn test_pay_errors_if_no_current_payment_reference() {
    let ctx = wallet_ctx();
    let wlt = wallet(ctx).await;

    let pid = Uuid::new_v4();

    let err = wlt.read().await.pay(pid, 123).await.unwrap_err();

    match err {
        Error::NoPrepareRef(id) => assert_eq!(id, pid),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_pay_errors_if_payment_reference_id_mismatch() {
    let ctx = wallet_ctx();
    let wlt = wallet(ctx).await;

    let prepared_pid = Uuid::new_v4();
    let actual_pid = Uuid::new_v4();

    wlt.read().await.current_payments.insert(
        prepared_pid,
        PayReference {
            request_id: prepared_pid,
            unit: CurrencyUnit::Sat,
            fees: TransactionFees::default(),
            ptype: WalletPaymentType::Token,
            memo: None,
        },
    );

    let err = wlt.read().await.pay(actual_pid, 123).await.unwrap_err();

    match err {
        Error::NoPrepareRef(id) => assert_eq!(id, actual_pid),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_pay_onchain() {
    let mut ctx = wallet_ctx();

    let pid = Uuid::new_v4();
    let tx_id = Uuid::new_v4();
    let quote_id = Uuid::new_v4();

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.client
        .expect_mint_url()
        .times(1)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    ctx.pocket
        .expect_pay_onchain_melt()
        .times(1)
        .returning(move |_request_id, _client| {
            Ok((
                bitcoin::Txid::all_zeros(),
                quote_id,
                HashMap::default(),
                Default::default(),
            ))
        });

    ctx.tx_repo.expect_store_tx().times(1).returning(move |tx| {
        assert_eq!(tx.direction, TransactionDirection::Outgoing);
        assert_eq!(tx.amount, Amount::ZERO);
        assert_eq!(tx.fees.swap, Amount::ZERO);
        assert_eq!(tx.fees.melt, Amount::ZERO);
        assert_eq!(tx.fees.network, Amount::ZERO);
        assert_eq!(tx.unit, CurrencyUnit::Sat);
        assert_eq!(tx.tstamp, 123);
        assert_eq!(tx.memo, Some("melt memo".to_string()));
        assert_eq!(tx.quote_id, Some(quote_id));
        assert_eq!(tx.payment_type, PaymentType::OnChain);
        assert_eq!(tx.status, TransactionStatus::Settled);
        Ok((tx_id, true))
    });

    let wlt = wallet(ctx).await;

    wlt.read().await.current_payments.insert(
        pid,
        PayReference {
            request_id: pid,
            unit: CurrencyUnit::Sat,
            fees: TransactionFees::default(),
            ptype: WalletPaymentType::OnChain,
            memo: Some("melt memo".to_string()),
        },
    );

    let (res_tx_id, token) = wlt.read().await.pay(pid, 123).await.unwrap();

    assert_eq!(res_tx_id, tx_id);
    assert!(token.is_none());
}

#[tokio::test]
async fn prepared_payments_pay_in_reverse_order() {
    let mut ctx = wallet_ctx();
    let token_pid = Uuid::new_v4();
    let melt_pid = Uuid::new_v4();

    ctx.client
        .expect_get_mint_keysets()
        .times(2)
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://mint.example").unwrap());
    ctx.pocket
        .expect_pay_onchain_melt()
        .times(1)
        .returning(|_request_id, _client| {
            Ok((
                bitcoin::Txid::all_zeros(),
                Uuid::new_v4(),
                HashMap::default(),
                Default::default(),
            ))
        });
    ctx.pocket
        .expect_send_proofs()
        .times(1)
        .returning(|_rid, _infos, _client, _safe| Ok(Default::default()));
    ctx.tx_repo
        .expect_store_tx()
        .times(2)
        .returning(|_tx| Ok((Uuid::new_v4(), true)));

    let wlt = wallet(ctx).await;
    for (pid, ptype) in [
        (token_pid, WalletPaymentType::Token),
        (melt_pid, WalletPaymentType::OnChain),
    ] {
        wlt.read().await.current_payments.insert(
            pid,
            PayReference {
                request_id: pid,
                unit: CurrencyUnit::Sat,
                fees: TransactionFees::default(),
                ptype,
                memo: None,
            },
        );
    }

    let (_, token) = wlt.read().await.pay(token_pid, 123).await.unwrap();
    assert!(token.is_some());
    let (_, token) = wlt.read().await.pay(melt_pid, 123).await.unwrap();
    assert!(token.is_none());

    let err = wlt.read().await.pay(token_pid, 123).await.unwrap_err();
    assert!(matches!(err, Error::NoPrepareRef(id) if id == token_pid));
}

#[tokio::test]
async fn prepared_payments_unknown_id_keeps_entries() {
    let ctx = wallet_ctx();
    let wlt = wallet(ctx).await;
    let pid = Uuid::new_v4();
    wlt.read().await.current_payments.insert(
        pid,
        PayReference {
            request_id: pid,
            unit: CurrencyUnit::Sat,
            fees: TransactionFees::default(),
            ptype: WalletPaymentType::Token,
            memo: None,
        },
    );

    let other = Uuid::new_v4();
    let err = wlt.read().await.pay(other, 123).await.unwrap_err();

    assert!(matches!(err, Error::NoPrepareRef(id) if id == other));
    assert_eq!(wlt.read().await.current_payments.len(), 1);
}

#[tokio::test]
async fn prepared_payments_cap_is_per_kind() {
    let wlt = wallet(wallet_ctx()).await;
    let tokens: Vec<Uuid> = (0..16).map(|_| Uuid::new_v4()).collect();
    let mk = |pid: Uuid, ptype| PayReference {
        request_id: pid,
        unit: CurrencyUnit::Sat,
        fees: TransactionFees::default(),
        ptype,
        memo: None,
    };
    for pid in &tokens {
        wlt.read()
            .await
            .current_payments
            .insert(*pid, mk(*pid, WalletPaymentType::Token));
    }
    let melt = Uuid::new_v4();
    wlt.read()
        .await
        .current_payments
        .insert(melt, mk(melt, WalletPaymentType::OnChain));
    let mut lost = 0;
    for p in &tokens {
        if wlt.read().await.current_payments.take(*p).is_none() {
            lost += 1;
        }
    }
    assert_eq!(
        lost, 0,
        "{lost} of 16 prepared token payments evicted by one melt prepare (cap is per kind)"
    );
}

#[tokio::test]
async fn protest_resolved_melt_stores_txid() {
    let mut ctx = wallet_ctx();
    let quote_id = Uuid::new_v4();
    let txid = bitcoin::Txid::from_byte_array([7u8; 32]);

    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://mint.example").unwrap());
    ctx.pocket
        .expect_protest_melt()
        .times(1)
        .returning(move |_| {
            Ok(MeltProtestResult {
                base: ProtestResult {
                    status: wire_common::ProtestStatus::Resolved,
                    result: Some((Amount::from(100u64), vec![])),
                },
                fees: bcr_wallet_core::types::TransactionFees {
                    network: Amount::from(3u64),
                    melt: Amount::from(7u64),
                    ..Default::default()
                },
                txid: Some(txid),
            })
        });
    ctx.tx_repo.expect_list_txs().returning(|| Ok(vec![]));
    ctx.tx_repo.expect_store_tx().times(1).returning(move |tx| {
        assert_eq!(tx.btc_tx_id, Some(txid));
        assert_eq!(tx.fees.network, Amount::from(3u64));
        assert_eq!(tx.fees.melt, Amount::from(7u64));
        assert_eq!(tx.quote_id, Some(quote_id));
        assert_eq!(tx.status, TransactionStatus::Settled);
        Ok((tx.id, true))
    });

    let wlt = wallet(ctx).await;
    let res = wlt.read().await.protest_melt(quote_id).await.unwrap();
    assert_eq!(res.status, wire_common::ProtestStatus::Resolved);
}

#[tokio::test]
async fn check_pending_melt_commitments_protests_paid_melt() {
    let mut ctx = wallet_ctx();
    let quote_id = Uuid::new_v4();
    let expiry = time::OffsetDateTime::now_utc().unix_timestamp() as u64 + 60;

    ctx.pocket
        .expect_list_melt_commitments()
        .times(1)
        .returning(move || Ok(vec![(quote_id, expiry)]));
    ctx.pocket
        .expect_protest_melt()
        .withf(move |q| *q == quote_id)
        .times(1)
        .returning(|_| {
            Ok(MeltProtestResult {
                base: ProtestResult {
                    status: wire_common::ProtestStatus::Offline,
                    result: None,
                },
                fees: Default::default(),
                txid: None,
            })
        });
    ctx.tx_repo.expect_list_txs().returning(move || {
        Ok(vec![Transaction {
            quote_id: Some(quote_id),
            btc_tx_id: Some(bitcoin::Txid::from_byte_array([7u8; 32])),
            ..reclaimable_tx(Amount::from(100u64))
        }])
    });

    let wlt = wallet(ctx).await;
    wlt.read()
        .await
        .check_pending_melt_commitments()
        .await
        .unwrap();
}

#[tokio::test]
async fn test_pay_contact() {
    let mut ctx = wallet_ctx();

    let pid = Uuid::new_v4();
    let tx_id = Uuid::new_v4();
    let contact_node_id = node_id(NODE_ID_1);
    let expected_node_id = contact_node_id.clone();

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.client
        .expect_mint_url()
        .times(2)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    ctx.nostr_transport
        .expect_relays()
        .return_const(vec![RelayUrl::from_str("wss://test.example.com").unwrap()]);

    ctx.contact_repo
        .expect_get_contacts_by_node_id()
        .times(1)
        .returning(|_| {
            let mut contact = test_contact();
            contact.nostr_relays = vec![RelayUrl::from_str("wss://relay.theirs").unwrap()];
            Ok(vec![contact])
        });

    ctx.nostr_transport
        .expect_fetch_relay_list()
        .times(1)
        .returning(|_, _| Ok(vec![]));

    ctx.nostr_transport
        .expect_send_private_msg()
        .times(1)
        .returning(|target, _payload| {
            let profile = Nip19Profile::from_bech32(&target).unwrap();
            assert!(
                profile
                    .relays
                    .contains(&RelayUrl::from_str("wss://relay.theirs").unwrap())
            );
            assert!(
                profile
                    .relays
                    .contains(&RelayUrl::from_str("wss://test.example.com").unwrap())
            );
            Ok(EventId::from_byte_array([0u8; 32]))
        });

    ctx.pocket
        .expect_send_proofs()
        .times(1)
        .returning(|_rid, _infos, _client, _swap| Ok(Default::default()));

    ctx.tx_repo.expect_store_tx().times(1).returning(move |tx| {
        assert_eq!(tx.direction, TransactionDirection::Outgoing);
        assert_eq!(tx.amount, Amount::ZERO);
        assert_eq!(tx.fees.swap, Amount::ZERO);
        assert_eq!(tx.fees.melt, Amount::ZERO);
        assert_eq!(tx.fees.network, Amount::ZERO);
        assert_eq!(tx.unit, CurrencyUnit::Sat);
        assert_eq!(tx.tstamp, 123);
        assert_eq!(tx.memo, Some("contact memo".to_string()));
        assert_eq!(tx.payment_type, PaymentType::Contact,);
        assert_eq!(tx.status, TransactionStatus::Pending);
        assert_eq!(tx.contact_node_id, Some(expected_node_id.clone()));
        assert!(tx.nostr_event_id.is_some());
        Ok((tx_id, true))
    });

    let wlt = wallet(ctx).await;

    wlt.read().await.current_payments.insert(
        pid,
        PayReference {
            request_id: pid,
            unit: CurrencyUnit::Sat,
            fees: TransactionFees::default(),
            ptype: WalletPaymentType::PaymentRequest {
                node_id: contact_node_id.clone(),
                payment_request_id: None,
            },
            memo: Some("contact memo".to_string()),
        },
    );

    let (res_tx_id, token) = wlt.read().await.pay(pid, 123).await.unwrap();

    assert_eq!(res_tx_id, tx_id);
    assert!(token.is_none());
}

#[tokio::test]
async fn test_recover_pending_stale_proofs() {
    let mut ctx = wallet_ctx();

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.pocket
        .expect_recover_pending_stale_proofs()
        .times(1)
        .returning(|_, _, _, _| Ok(Amount::from(10)));

    ctx.tx_repo.expect_list_txs().returning(|| Ok(vec![]));

    let wlt = wallet(ctx).await;
    let recovered = wlt
        .read()
        .await
        .recover_pending_stale_proofs()
        .await
        .unwrap();
    let mut expected = BTreeMap::default();
    expected.insert(CurrencyUnit::default(), Amount::from(10));
    assert_eq!(recovered, expected);
}

#[tokio::test]
async fn recover_pending_stale_proofs_is_unit_aware() {
    let mut ctx = wallet_ctx();
    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    let (_, _, proofs) = test_keyset_and_proofs(&[Amount::from(8), Amount::from(16)]);
    let sat_y = proofs[0].y().unwrap();
    let eur_y = proofs[1].y().unwrap();
    let sat_tx = Transaction {
        ys: vec![sat_y],
        ..reclaimable_tx(Amount::from(8))
    };
    let eur_tx = Transaction {
        unit: CurrencyUnit::Eur,
        ys: vec![eur_y],
        ..reclaimable_tx(Amount::from(16))
    };
    ctx.tx_repo
        .expect_list_txs()
        .times(1)
        .returning(move || Ok(vec![sat_tx.clone(), eur_tx.clone()]));

    let mut sat = MockUnitPocket::new();
    sat.expect_recover_pending_stale_proofs()
        .times(1)
        .withf(move |ys, _, _, _| ys == [sat_y])
        .returning(|_, _, _, _| Ok(Amount::from(10)));
    let mut eur = MockUnitPocket::new();
    eur.expect_recover_pending_stale_proofs()
        .times(1)
        .withf(move |ys, _, _, _| ys == [eur_y])
        .returning(|_, _, _, _| Ok(Amount::from(20)));

    let wlt = wallet(ctx).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (CurrencyUnit::Sat, maintenance_test_slot(sat)),
            (CurrencyUnit::Eur, maintenance_test_slot(eur)),
        ]),
    );

    let recovered = wlt
        .read()
        .await
        .recover_pending_stale_proofs()
        .await
        .unwrap();
    assert_eq!(recovered.len(), 2);
    assert_eq!(recovered[&CurrencyUnit::Sat], Amount::from(10));
    assert_eq!(recovered[&CurrencyUnit::Eur], Amount::from(20));
}

#[tokio::test]
async fn test_reclaim_tx_errors_if_transaction_cant_be_reclaimed() {
    let mut ctx = wallet_ctx();
    ctx.journal.expect_load().returning(|| Ok(HashMap::new()));
    let tx_id = Uuid::new_v4();

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    let tx = Transaction {
        status: TransactionStatus::Settled,
        ..reclaimable_tx(Amount::from(10))
    };

    ctx.tx_repo
        .expect_load_tx()
        .times(2)
        .returning(move |_| Ok(tx.clone()));

    let wlt = wallet(ctx).await;
    let err = wlt.read().await.reclaim_tx(tx_id).await.unwrap_err();

    match err {
        Error::TransactionCantBeReclaimed(id) => assert_eq!(id, tx_id),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_reclaim_tx_sets_settled_if_nothing_reclaimed() {
    let mut ctx = wallet_ctx();
    ctx.journal.expect_load().returning(|| Ok(HashMap::new()));
    let tx_id = Uuid::new_v4();
    let tx = reclaimable_tx(Amount::from(10));

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.client
        .expect_post_check_state()
        .times(1)
        .returning(|_| Ok(vec![]));

    ctx.tx_repo
        .expect_load_tx()
        .times(2)
        .returning(move |_| Ok(tx.clone()));

    ctx.pocket
        .expect_reclaim_proofs()
        .times(1)
        .returning(|_, _, _, _| Ok(Amount::ZERO));

    ctx.tx_repo
        .expect_update_status()
        .times(1)
        .withf(|_, status| *status == TransactionStatus::Settled)
        .returning(|_, _| Ok(None));

    let wlt = wallet(ctx).await;
    let amount = wlt.read().await.reclaim_tx(tx_id).await.unwrap();

    assert_eq!(amount, Amount::ZERO);
}

#[tokio::test]
async fn test_reclaim_tx_creates_second_linked_tx() {
    let mut ctx = wallet_ctx();
    ctx.journal.expect_load().returning(|| Ok(HashMap::new()));
    let tx = reclaimable_tx(Amount::from(10));
    let tx_id = tx.id;

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.client
        .expect_post_check_state()
        .times(1)
        .returning(|_| Ok(vec![]));

    ctx.tx_repo
        .expect_load_tx()
        .times(3)
        .returning(only_stored(tx));

    // store new tx
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .returning(move |_| Ok((Uuid::new_v4(), true)));

    ctx.pocket
        .expect_reclaim_proofs()
        .times(1)
        .returning(|_, _, _, _| Ok(Amount::from(7)));

    // update status of initial transaction to Settled
    ctx.tx_repo
        .expect_update_status()
        .times(1)
        .withf(|_, status| *status == TransactionStatus::Settled)
        .returning(|_, _| Ok(None));

    // link txs
    ctx.tx_repo
        .expect_link_txs()
        .times(1)
        .returning(|_, _, _| Ok(()));

    let wlt = wallet(ctx).await;
    let amount = wlt.read().await.reclaim_tx(tx_id).await.unwrap();

    assert_eq!(amount, Amount::from(7));
}

#[tokio::test]
async fn reclaim_tx_uses_transaction_unit() {
    let mut ctx = wallet_ctx();
    let (_, _, proofs) = test_keyset_and_proofs(&[Amount::from(8)]);
    let y = proofs[0].y().unwrap();
    let tx = Transaction {
        unit: CurrencyUnit::Eur,
        ys: vec![y],
        ..reclaimable_tx(Amount::from(10))
    };
    let tx_id = tx.id;
    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_post_check_state()
        .times(1)
        .withf(move |request| request.ys == vec![y])
        .returning(|_| Ok(vec![]));
    ctx.tx_repo
        .expect_load_tx()
        .times(3)
        .returning(only_stored(tx));
    ctx.tx_repo.expect_store_tx().times(1).returning(|tx| {
        assert_eq!(tx.unit, CurrencyUnit::Eur);
        assert_eq!(tx.amount, Amount::from(10));
        assert_eq!(tx.fees.swap, Amount::from(3));
        assert_eq!(tx.status, TransactionStatus::Canceled);

        Ok((tx.id, true))
    });
    ctx.tx_repo
        .expect_update_status()
        .times(1)
        .withf(move |id, status| *id == tx_id && *status == TransactionStatus::Settled)
        .returning(|_, _| Ok(None));
    ctx.tx_repo
        .expect_link_txs()
        .times(1)
        .returning(|_, _, _| Ok(()));
    let sat = MockUnitPocket::new();
    let mut eur = MockUnitPocket::new();
    eur.expect_reclaim_proofs()
        .times(1)
        .withf(move |ys, _, _, _| ys == [y])
        .returning(|_, _, _, _| Ok(Amount::from(7)));
    let mut eur_journal = MockMigrationJournalRepository::new();
    eur_journal
        .expect_load()
        .times(2)
        .returning(|| Ok(HashMap::new()));
    let wlt = wallet(ctx).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (CurrencyUnit::Sat, maintenance_test_slot(sat)),
            (
                CurrencyUnit::Eur,
                PocketSlot {
                    pocket: Box::new(eur),
                    journal: Arc::new(eur_journal),
                },
            ),
        ]),
    );
    let amount = wlt.read().await.reclaim_tx(tx_id).await.unwrap();
    assert_eq!(amount, Amount::from(7));
}

#[tokio::test]
async fn refresh_tx_checks_transaction_unit_journal() {
    let mut ctx = wallet_ctx();
    let (_, entry) = balance_test_journal_entry(CurrencyUnit::Eur, [2u8; 32], 8, None);
    let y = entry.proof.y().unwrap();
    let tx = Transaction {
        unit: CurrencyUnit::Eur,
        ys: vec![y],
        ..reclaimable_tx(Amount::from(8))
    };
    let tx_id = tx.id;
    ctx.tx_repo
        .expect_load_tx()
        .times(1)
        .returning(only_stored(tx));

    let mut eur_journal = MockMigrationJournalRepository::new();
    eur_journal
        .expect_load()
        .times(1)
        .returning(move || Ok(HashMap::from([(y, entry.clone())])));
    let wlt = wallet(ctx).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (
                CurrencyUnit::Sat,
                maintenance_test_slot(MockUnitPocket::new()),
            ),
            (
                CurrencyUnit::Eur,
                PocketSlot {
                    pocket: Box::new(MockUnitPocket::new()),
                    journal: Arc::new(eur_journal),
                },
            ),
        ]),
    );
    assert!(!wlt.read().await.refresh_tx(tx_id).await.unwrap());
}

#[tokio::test]
async fn refresh_txs_checks_journals_by_unit() {
    let mut ctx = wallet_ctx();
    let (_, _, proofs) = test_keyset_and_proofs(&[Amount::from(8)]);
    let sat_y = proofs[0].y().unwrap();
    let (_, eur_entry) = balance_test_journal_entry(CurrencyUnit::Eur, [3u8; 32], 16, None);
    let eur_y = eur_entry.proof.y().unwrap();
    let sat_tx = Transaction {
        ys: vec![sat_y],
        ..reclaimable_tx(Amount::from(8))
    };
    let eur_tx = Transaction {
        unit: CurrencyUnit::Eur,
        ys: vec![eur_y],
        ..reclaimable_tx(Amount::from(16))
    };
    ctx.tx_repo
        .expect_list_txs()
        .times(1)
        .returning(move || Ok(vec![sat_tx.clone(), eur_tx.clone()]));
    ctx.client
        .expect_post_check_state()
        .times(1)
        .withf(move |request| request.ys == vec![sat_y])
        .returning(|_| Ok(vec![]));
    let mut sat_journal = MockMigrationJournalRepository::new();
    sat_journal
        .expect_load()
        .times(1)
        .returning(|| Ok(HashMap::new()));
    let mut eur_journal = MockMigrationJournalRepository::new();
    eur_journal
        .expect_load()
        .times(1)
        .returning(move || Ok(HashMap::from([(eur_y, eur_entry.clone())])));
    let wlt = wallet(ctx).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (
                CurrencyUnit::Sat,
                PocketSlot {
                    pocket: Box::new(MockUnitPocket::new()),
                    journal: Arc::new(sat_journal),
                },
            ),
            (
                CurrencyUnit::Eur,
                PocketSlot {
                    pocket: Box::new(MockUnitPocket::new()),
                    journal: Arc::new(eur_journal),
                },
            ),
        ]),
    );
    assert_eq!(wlt.read().await.refresh_txs().await.unwrap(), 0);
}

#[tokio::test]
async fn finish_migration_visits_all_pockets() {
    let mut ctx = wallet_ctx();
    ctx.tx_repo
        .expect_list_txs()
        .times(1)
        .returning(|| Ok(vec![]));
    let slot = || {
        let mut journal = MockMigrationJournalRepository::new();
        journal
            .expect_load()
            .times(2)
            .returning(|| Ok(HashMap::new()));
        journal.expect_prune_swapped().times(1).returning(|| Ok(()));
        PocketSlot {
            pocket: Box::new(MockUnitPocket::new()),
            journal: Arc::new(journal),
        }
    };
    let wlt = wallet(ctx).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([(CurrencyUnit::Sat, slot()), (CurrencyUnit::Eur, slot())]),
    );
    wlt.read().await.finish_migration().await.unwrap();
}

#[tokio::test]
async fn retried_send_of_the_same_proofs_keeps_its_transaction_id() {
    let mut ctx = wallet_ctx();
    let pid = Uuid::new_v4();
    let (_info, _keyset, proofs) = test_keyset_and_proofs(&[Amount::from(8), Amount::from(4)]);
    let sent: HashMap<cashu::PublicKey, cashu::Proof> = proofs
        .into_iter()
        .map(|proof| (proof.y().unwrap(), proof))
        .collect();
    let ys: Vec<cashu::PublicKey> = sent.keys().copied().collect();
    let id = Transaction::derive_id(TransactionDirection::Outgoing, &ys);

    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://mint.example").unwrap());
    ctx.pocket
        .expect_send_proofs()
        .times(2)
        .returning(move |_, _, _, _| Ok((sent.clone(), Default::default())));
    ctx.tx_repo
        .expect_store_tx()
        .withf(move |tx| tx.id == id)
        .times(2)
        .returning(|tx| Ok((tx.id, true)));

    let wlt = wallet(ctx).await;
    for _ in 0..2 {
        wlt.read().await.current_payments.insert(
            pid,
            PayReference {
                request_id: pid,
                unit: CurrencyUnit::Sat,
                fees: TransactionFees::default(),
                ptype: WalletPaymentType::Token,
                memo: None,
            },
        );
        let (tx_id, _token) = wlt.read().await.pay(pid, 123).await.unwrap();
        assert_eq!(tx_id, id);
    }
}

#[tokio::test]
async fn test_list_txs_all_sorts() {
    for sort in [
        TransactionSort::TimeAsc,
        TransactionSort::TimeDesc,
        TransactionSort::AmountAsc,
        TransactionSort::AmountDesc,
    ] {
        let txs = sample_txs();
        let expected = sort_expected(txs.clone(), sort);

        let mut ctx = wallet_ctx();
        match sort {
            TransactionSort::TimeAsc | TransactionSort::TimeDesc => {
                expect_list_txs_by_time(&mut ctx.tx_repo, txs.clone(), 1);
            }
            TransactionSort::AmountAsc | TransactionSort::AmountDesc => {
                ctx.tx_repo
                    .expect_list_txs()
                    .times(1)
                    .returning(move || Ok(txs.clone()));
            }
        }

        let wlt = wallet(ctx).await;
        let ListTransactionsResult {
            txs, next_cursor, ..
        } = wlt
            .read()
            .await
            .list_txs(TransactionFilters::default(), sort, 20, None)
            .await
            .unwrap();

        assert_eq!(tx_ids(&txs), tx_ids(&expected));
        assert!(next_cursor.is_none());
    }
}

#[tokio::test]
async fn test_list_txs_paginates_without_overlap() {
    let txs = sample_txs();
    let expected = sort_expected(txs.clone(), TransactionSort::TimeDesc);

    let mut ctx = wallet_ctx();
    expect_list_txs_by_time(&mut ctx.tx_repo, txs.clone(), 3);

    let wlt = wallet(ctx).await;

    let res1 = wlt
        .read()
        .await
        .list_txs(
            TransactionFilters::default(),
            TransactionSort::TimeDesc,
            2,
            None,
        )
        .await
        .unwrap();
    let page1 = res1.txs;
    let cursor1 = res1.next_cursor;

    assert_eq!(tx_ids(&page1), tx_ids(&expected[0..2]));
    assert_eq!(
        cursor1,
        Some(TransactionCursor::from_tx(
            page1.last().unwrap(),
            TransactionSort::TimeDesc
        ))
    );

    let res2 = wlt
        .read()
        .await
        .list_txs(
            TransactionFilters::default(),
            TransactionSort::TimeDesc,
            2,
            cursor1,
        )
        .await
        .unwrap();
    let page2 = res2.txs;
    let cursor2 = res2.next_cursor;

    assert_eq!(tx_ids(&page2), tx_ids(&expected[2..4]));
    assert_eq!(
        cursor2,
        Some(TransactionCursor::from_tx(
            page2.last().unwrap(),
            TransactionSort::TimeDesc
        ))
    );

    let res3 = wlt
        .read()
        .await
        .list_txs(
            TransactionFilters::default(),
            TransactionSort::TimeDesc,
            2,
            cursor2,
        )
        .await
        .unwrap();
    let page3 = res3.txs;
    let cursor3 = res3.next_cursor;

    assert_eq!(tx_ids(&page3), tx_ids(&expected[4..6]));
    assert!(cursor3.is_none());

    let all_ids = [tx_ids(&page1), tx_ids(&page2), tx_ids(&page3)].concat();
    let unique_ids: std::collections::BTreeSet<_> = all_ids.iter().collect();

    assert_eq!(all_ids.len(), expected.len());
    assert_eq!(unique_ids.len(), expected.len());
    assert_eq!(all_ids, tx_ids(&expected));
}

#[tokio::test]
async fn test_list_txs_applies_filters_and_inclusive_time_range() {
    let txs = sample_txs();
    let filters = TransactionFilters {
        payment_types: vec![PaymentType::Token],
        statuses: vec![TransactionStatus::Pending],
        direction: Some(TransactionDirection::Incoming),
        time_range: Some(TimeRange {
            from: Some(100),
            to: Some(300),
        }),
    };

    let mut expected: Vec<_> = txs
        .clone()
        .into_iter()
        .filter(|tx| {
            tx.payment_type == PaymentType::Token
                && tx.status == TransactionStatus::Pending
                && tx.direction == TransactionDirection::Incoming
                && tx.tstamp >= 100
                && tx.tstamp <= 300
        })
        .collect();

    expected = sort_expected(expected, TransactionSort::TimeDesc);

    let mut ctx = wallet_ctx();
    expect_list_txs_by_time(&mut ctx.tx_repo, txs.clone(), 1);

    let wlt = wallet(ctx).await;
    let ListTransactionsResult {
        txs, next_cursor, ..
    } = wlt
        .read()
        .await
        .list_txs(filters, TransactionSort::TimeDesc, 2, None)
        .await
        .unwrap();

    assert_eq!(tx_ids(&txs), tx_ids(&expected));
    assert!(next_cursor.is_none());
    assert!(txs.iter().any(|tx| tx.tstamp == 300));
}

#[tokio::test]
async fn test_list_txs_next_cursor_uses_last_returned_tx() {
    let txs = sample_txs();
    let expected = sort_expected(txs.clone(), TransactionSort::TimeDesc);

    let mut ctx = wallet_ctx();
    expect_list_txs_by_time(&mut ctx.tx_repo, txs.clone(), 1);

    let wlt = wallet(ctx).await;

    let ListTransactionsResult {
        txs, next_cursor, ..
    } = wlt
        .read()
        .await
        .list_txs(
            TransactionFilters::default(),
            TransactionSort::TimeDesc,
            5,
            None,
        )
        .await
        .unwrap();

    assert_eq!(tx_ids(&txs), tx_ids(&expected[0..5]));
    assert_eq!(
        next_cursor,
        Some(TransactionCursor::from_tx(
            txs.last().unwrap(),
            TransactionSort::TimeDesc,
        ))
    );

    assert_ne!(
        next_cursor,
        Some(TransactionCursor::from_tx(
            &expected[5],
            TransactionSort::TimeDesc,
        ))
    );
}

#[tokio::test]
async fn test_list_txs_cursor_transaction_does_not_need_to_exist() {
    let txs = sample_txs();
    let expected = sort_expected(txs.clone(), TransactionSort::TimeDesc);

    let cursor_tx = expected[5].clone();
    let cursor = TransactionCursor::from_tx(&cursor_tx, TransactionSort::TimeDesc);

    let mut txs_without_cursor = txs.clone();
    txs_without_cursor.retain(|tx| tx.id != cursor_tx.id);

    let expected_after_cursor: Vec<_> =
        sort_expected(txs_without_cursor.clone(), TransactionSort::TimeDesc)
            .into_iter()
            .filter(|tx| cursor.tx_is_after(tx))
            .take(6)
            .collect();

    let mut ctx = wallet_ctx();
    expect_list_txs_by_time(&mut ctx.tx_repo, txs_without_cursor.clone(), 1);

    let wlt = wallet(ctx).await;
    let ListTransactionsResult { txs, .. } = wlt
        .read()
        .await
        .list_txs(
            TransactionFilters::default(),
            TransactionSort::TimeDesc,
            6,
            Some(cursor),
        )
        .await
        .unwrap();

    assert_eq!(tx_ids(&txs), tx_ids(&expected_after_cursor));
}

#[tokio::test]
async fn test_req_payment_from_contact() {
    let mut ctx = wallet_ctx();
    let relay = RelayUrl::from_str("wss://contact.example.com").unwrap();
    let contact = Contact {
        nostr_relays: vec![relay.clone()],
        ..test_contact()
    };
    let expected_npub = node_id(NODE_ID_1).npub();

    ctx.nostr_transport
        .expect_send_private_msg()
        .times(1)
        .withf(move |recipient, _| {
            Nip19Profile::from_bech32(recipient)
                .is_ok_and(|p| p.public_key == expected_npub && p.relays == vec![relay.clone()])
        })
        .returning(|_, _| Ok(EventId::from_byte_array([0u8; 32])));
    ctx.nostr_transport
        .expect_fetch_relay_list()
        .times(1)
        .returning(|_, _| Err(TransportError::Network("offline".to_string())));
    ctx.contact_repo
        .expect_get_contact()
        .times(2)
        .returning(move |_| Ok(Some(contact.clone())));
    ctx.payment_request_repo
        .expect_add_payment_request()
        .times(1)
        .returning(|_| Ok(()));
    ctx.client
        .expect_mint_url()
        .times(1)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    let wlt = wallet(ctx).await;
    let _uuid = wlt
        .read()
        .await
        .request_payment_from_contact(
            Uuid::new_v4(),
            Amount::from(100),
            CurrencyUnit::Sat,
            None,
            None,
        )
        .await
        .expect("request payment from contact works");
}

async fn req_payment_from_node_id_with(
    fetched: fn() -> bcr_wallet_transport::error::Result<Vec<RelayUrl>>,
    sent: fn() -> bcr_wallet_transport::error::Result<EventId>,
    expected_relays: Vec<RelayUrl>,
    queued: usize,
) {
    let mut ctx = wallet_ctx();
    let target = node_id(NODE_ID_1);
    let own_relay = RelayUrl::from_str("wss://own.example.com").unwrap();

    ctx.nostr_transport
        .expect_relays()
        .times(1)
        .return_const(vec![own_relay.clone()]);
    let expected_npub = target.npub();
    ctx.nostr_transport
        .expect_fetch_relay_list()
        .times(1)
        .withf(move |npub, relays| *npub == expected_npub && *relays == vec![own_relay.clone()])
        .returning(move |_, _| fetched());
    let expected_npub = target.npub();
    let is_target = move |recipient: &str| {
        Nip19Profile::from_bech32(recipient)
            .is_ok_and(|p| p.public_key == expected_npub && p.relays == expected_relays)
    };
    let is_sent_target = is_target.clone();
    ctx.nostr_transport
        .expect_send_private_msg()
        .times(1)
        .withf(move |recipient, _| is_sent_target(recipient))
        .returning(move |_, _| sent());
    ctx.nostr_transport
        .expect_queue_retry_message()
        .times(queued)
        .withf(move |recipient, _| recipient.as_deref().is_some_and(&is_target))
        .returning(|_, _| Ok(()));
    let expected_node_id = target.clone();
    ctx.payment_request_repo
        .expect_add_payment_request()
        .times(1)
        .withf(move |req| {
            req.node_id.as_ref() == Some(&expected_node_id)
                && req.amount == Amount::from(100)
                && req.direction == PaymentRequestDirection::Outgoing
                && req.state == PaymentRequestState::Pending
        })
        .returning(|_| Ok(()));
    ctx.client
        .expect_mint_url()
        .times(1)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    let wlt = wallet(ctx).await;
    wlt.read()
        .await
        .request_payment_from_node_id(target, Amount::from(100), CurrencyUnit::Sat, None, None)
        .await
        .expect("request payment from node id works");
}

fn their_relays() -> Vec<RelayUrl> {
    vec![RelayUrl::from_str("wss://their.example.com").unwrap()]
}

fn own_relays() -> Vec<RelayUrl> {
    vec![RelayUrl::from_str("wss://own.example.com").unwrap()]
}

fn sent_ok() -> bcr_wallet_transport::error::Result<EventId> {
    Ok(EventId::from_byte_array([0u8; 32]))
}

#[tokio::test]
async fn test_req_payment_from_node_id() {
    req_payment_from_node_id_with(|| Ok(their_relays()), sent_ok, their_relays(), 0).await;
}

#[tokio::test]
async fn test_req_payment_from_node_id_falls_back_to_own_relays_when_none_announced() {
    req_payment_from_node_id_with(|| Ok(vec![]), sent_ok, own_relays(), 0).await;
}

#[tokio::test]
async fn test_req_payment_from_node_id_falls_back_to_own_relays_when_lookup_fails() {
    req_payment_from_node_id_with(
        || Err(TransportError::Network("offline".to_string())),
        sent_ok,
        own_relays(),
        0,
    )
    .await;
}

#[tokio::test]
async fn test_req_payment_from_node_id_queues_when_send_fails() {
    req_payment_from_node_id_with(
        || Ok(their_relays()),
        || {
            Err(TransportError::NostrSendPrivateMsg(
                EventId::from_byte_array([1u8; 32]),
            ))
        },
        their_relays(),
        1,
    )
    .await;
}

#[tokio::test]
async fn test_req_payment_from_node_id_wrong_network() {
    let ctx = wallet_ctx();
    let wlt = wallet(ctx).await;
    let res = wlt
        .read()
        .await
        .request_payment_from_node_id(
            NodeId::new(test_other_pub_key(), bitcoin::Network::Bitcoin),
            Amount::from(100),
            CurrencyUnit::Sat,
            None,
            None,
        )
        .await;
    assert!(matches!(res, Err(Error::InvalidNetwork(..))));
}

#[tokio::test]
async fn test_list_payment_requests() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Incoming,
        PaymentRequestState::Pending,
    );

    ctx.payment_request_repo
        .expect_list_payment_requests()
        .times(1)
        .returning(move |direction, states| {
            assert_eq!(direction, PaymentRequestDirection::Incoming);
            assert_eq!(states, vec![PaymentRequestState::Pending]);
            Ok(vec![req.clone()])
        });

    let wlt = wallet(ctx).await;

    let res = wlt
        .read()
        .await
        .list_payment_requests(
            PaymentRequestDirection::Incoming,
            vec![PaymentRequestState::Pending],
        )
        .await
        .unwrap();

    assert_eq!(res.len(), 1);
    assert_eq!(res[0].id, req_id);
}

#[tokio::test]
async fn test_get_payment_request() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Incoming,
        PaymentRequestState::Pending,
    );

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |id| {
            assert_eq!(id, req_id);
            Ok(Some(req.clone()))
        });

    let wlt = wallet(ctx).await;

    let res = wlt.read().await.get_payment_request(req_id).await.unwrap();

    assert_eq!(res.unwrap().id, req_id);
}

#[tokio::test]
async fn test_add_payment_request() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Incoming,
        PaymentRequestState::Pending,
    );

    ctx.payment_request_repo
        .expect_add_payment_request()
        .times(1)
        .returning(move |stored| {
            assert_eq!(stored.id, req_id);
            assert_eq!(stored.direction, PaymentRequestDirection::Incoming);
            assert_eq!(stored.state, PaymentRequestState::Pending);
            Ok(())
        });

    let wlt = wallet(ctx).await;

    wlt.read().await.add_payment_request(req).await.unwrap();
}

#[tokio::test]
async fn test_reject_payment_request_sets_rejected() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Incoming,
        PaymentRequestState::Pending,
    );

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |id| {
            assert_eq!(id, req_id);
            Ok(Some(req.clone()))
        });

    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .times(1)
        .returning(move |id, transition| {
            assert_eq!(id, req_id);
            assert_eq!(transition.target_state, PaymentRequestState::Rejected);
            Ok(PaymentRequestTransitionOutcome::Applied)
        });
    ctx.contact_repo
        .expect_get_contacts_by_node_id()
        .times(1)
        .returning(|_| Ok(vec![]));
    ctx.nostr_transport
        .expect_relays()
        .return_const(Vec::<RelayUrl>::new());
    let fetched_relay = RelayUrl::from_str("wss://counterparty.example.com").unwrap();
    let expected_relays = vec![fetched_relay.clone()];
    ctx.nostr_transport
        .expect_fetch_relay_list()
        .times(1)
        .returning(move |_, _| Ok(vec![fetched_relay.clone()]));
    ctx.nostr_transport
        .expect_send_private_msg()
        .times(1)
        .returning(move |target, _payload| {
            let profile = Nip19Profile::from_bech32(&target).unwrap();
            assert_eq!(profile.public_key, node_id(NODE_ID_1).npub());
            assert_eq!(profile.relays, expected_relays);
            Ok(EventId::from_byte_array([0u8; 32]))
        });

    let wlt = wallet(ctx).await;

    wlt.read()
        .await
        .reject_payment_request(req_id)
        .await
        .unwrap();
}

#[tokio::test]
async fn test_reject_payment_request_errors_if_already_resolved() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Incoming,
        PaymentRequestState::Rejected,
    );

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |_| Ok(Some(req.clone())));

    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .times(1)
        .returning(move |_, _| Ok(PaymentRequestTransitionOutcome::AlreadyApplied));

    let wlt = wallet(ctx).await;

    let err = wlt
        .read()
        .await
        .reject_payment_request(req_id)
        .await
        .unwrap_err();

    match err {
        Error::PaymentRequestInWrongState(id) => assert_eq!(id, req_id),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_reject_payment_request_errors_if_not_found() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |id| {
            assert_eq!(id, req_id);
            Ok(None)
        });

    let wlt = wallet(ctx).await;

    let err = wlt
        .read()
        .await
        .reject_payment_request(req_id)
        .await
        .unwrap_err();

    match err {
        Error::PaymentRequestNotFound(id) => assert_eq!(id, req_id),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_reject_payment_request_errors_if_outgoing() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Outgoing,
        PaymentRequestState::Pending,
    );

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |_| Ok(Some(req.clone())));

    let wlt = wallet(ctx).await;

    let err = wlt
        .read()
        .await
        .reject_payment_request(req_id)
        .await
        .unwrap_err();

    match err {
        Error::PaymentRequestInWrongState(id) => assert_eq!(id, req_id),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_cancel_payment_request_sets_canceled() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Outgoing,
        PaymentRequestState::Pending,
    );

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |id| {
            assert_eq!(id, req_id);
            Ok(Some(req.clone()))
        });

    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .times(1)
        .returning(move |id, transition| {
            assert_eq!(id, req_id);
            assert_eq!(transition.target_state, PaymentRequestState::Canceled);
            Ok(PaymentRequestTransitionOutcome::Applied)
        });
    ctx.contact_repo
        .expect_get_contacts_by_node_id()
        .times(1)
        .returning(|_| Ok(vec![]));
    ctx.nostr_transport
        .expect_relays()
        .return_const(Vec::<RelayUrl>::new());
    ctx.nostr_transport
        .expect_fetch_relay_list()
        .times(1)
        .returning(|_, _| Ok(vec![]));
    ctx.nostr_transport
        .expect_send_private_msg()
        .times(1)
        .returning(|_target, _payload| Ok(EventId::from_byte_array([0u8; 32])));

    let wlt = wallet(ctx).await;

    wlt.read()
        .await
        .cancel_payment_request(req_id)
        .await
        .unwrap();
}

#[tokio::test]
async fn test_cancel_payment_request_errors_if_incoming() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Incoming,
        PaymentRequestState::Pending,
    );

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |_| Ok(Some(req.clone())));

    let wlt = wallet(ctx).await;

    let err = wlt
        .read()
        .await
        .cancel_payment_request(req_id)
        .await
        .unwrap_err();

    match err {
        Error::PaymentRequestInWrongState(id) => assert_eq!(id, req_id),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_mark_payment_request_as_paid_sets_paid_state() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let tx_id = Uuid::new_v4();

    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .times(1)
        .returning(move |id, transition| {
            assert_eq!(id, req_id);
            assert_eq!(transition.target_state, PaymentRequestState::Paid { tx_id });
            assert_eq!(transition.actor, Some(node_id(NODE_ID_1)));
            assert_eq!(transition.origin, PaymentRequestActionOrigin::Local);
            Ok(PaymentRequestTransitionOutcome::Applied)
        });

    let wlt = wallet(ctx).await;

    wlt.read()
        .await
        .mark_payment_request_as_paid(
            req_id,
            tx_id,
            node_id(NODE_ID_1),
            PaymentRequestActionOrigin::Local,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn test_mark_payment_request_as_paid_errors_if_not_found() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let tx_id = Uuid::new_v4();

    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .times(1)
        .returning(move |id, _| {
            Err(bcr_wallet_persistence::error::Error::PaymentRequestNotFound(id.to_string()))
        });

    let wlt = wallet(ctx).await;

    let err = wlt
        .read()
        .await
        .mark_payment_request_as_paid(
            req_id,
            tx_id,
            node_id(NODE_ID_1),
            PaymentRequestActionOrigin::Local,
        )
        .await
        .unwrap_err();

    match err {
        Error::PaymentRequestNotFound(id) => assert_eq!(id, req_id),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_mark_payment_request_as_paid_errors_if_conflicted() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let tx_id = Uuid::new_v4();

    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .times(1)
        .returning(move |_, _| Ok(PaymentRequestTransitionOutcome::Conflicted));

    let wlt = wallet(ctx).await;

    let err = wlt
        .read()
        .await
        .mark_payment_request_as_paid(
            req_id,
            tx_id,
            node_id(NODE_ID_1),
            PaymentRequestActionOrigin::Local,
        )
        .await
        .unwrap_err();

    match err {
        Error::PaymentRequestInWrongState(id) => assert_eq!(id, req_id),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_prepare_pay_payment_request_errors_if_not_found() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |id| {
            assert_eq!(id, req_id);
            Ok(None)
        });

    let wlt = wallet(ctx).await;

    let err = wlt
        .read()
        .await
        .prepare_pay_payment_request(req_id)
        .await
        .unwrap_err();

    match err {
        Error::PaymentRequestNotFound(id) => assert_eq!(id, req_id),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_prepare_pay_payment_request_errors_if_outgoing() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Outgoing,
        PaymentRequestState::Pending,
    );

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |_| Ok(Some(req.clone())));

    let wlt = wallet(ctx).await;

    let err = wlt
        .read()
        .await
        .prepare_pay_payment_request(req_id)
        .await
        .unwrap_err();

    match err {
        Error::PaymentRequestInWrongState(id) => assert_eq!(id, req_id),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_prepare_pay_payment_request_succeeds_without_contact() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Incoming,
        PaymentRequestState::Pending,
    );
    let requester = req.node_id.clone().unwrap();

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |_| Ok(Some(req.clone())));

    ctx.contact_repo.expect_get_contacts_by_node_id().never();
    ctx.contact_repo.expect_get_contact().never();

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.pocket
        .expect_prepare_send()
        .times(1)
        .returning(|_amount, _infos| Ok(Default::default()));

    let wlt = wallet(ctx).await;

    let summary = wlt
        .read()
        .await
        .prepare_pay_payment_request(req_id)
        .await
        .unwrap();

    let binding = wlt.read().await;
    let pref = binding.current_payments.take(summary.request_id).unwrap();
    match &pref.ptype {
        WalletPaymentType::PaymentRequest {
            node_id,
            payment_request_id,
        } => {
            assert_eq!(node_id, &requester);
            assert_eq!(payment_request_id, &Some(req_id));
        }
        other => panic!("unexpected payment type: {other:?}"),
    }
}

#[tokio::test]
async fn test_prepare_pay_to_contact_errors_if_contact_missing() {
    let mut ctx = wallet_ctx();
    let contact_id = Uuid::new_v4();

    ctx.contact_repo
        .expect_get_contact()
        .times(1)
        .returning(|_| Ok(None));

    let wlt = wallet(ctx).await;

    let err = wlt
        .read()
        .await
        .prepare_pay_to_contact(contact_id, Amount::from(321), CurrencyUnit::Sat, None)
        .await
        .unwrap_err();

    match err {
        Error::ContactNotFound(id) => assert_eq!(id, contact_id.to_string()),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_prepare_pay_payment_request_errors_if_unit_mismatch() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = PaymentRequest {
        unit: CurrencyUnit::Usd,
        ..payment_request_with(
            req_id,
            PaymentRequestDirection::Incoming,
            PaymentRequestState::Pending,
        )
    };

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |_| Ok(Some(req.clone())));

    let wlt = wallet(ctx).await;

    let res = wlt.read().await.prepare_pay_payment_request(req_id).await;

    assert!(matches!(res, Err(Error::InvalidCurrencyUnit(..))));
    assert_eq!(wlt.read().await.current_payments.len(), 0);
}

#[tokio::test]
async fn prepare_pay_by_token_rejects_a_unit_without_a_pocket() {
    // the mock pocket has no expectations: reaching it panics
    let wlt = wallet(wallet_ctx()).await;

    let res = wlt
        .read()
        .await
        .prepare_pay_by_token(Amount::from(1), CurrencyUnit::Eur, None)
        .await;

    assert!(matches!(res, Err(Error::InvalidCurrencyUnit(u)) if u == "eur"));
    assert_eq!(wlt.read().await.current_payments.len(), 0);
}

#[tokio::test]
async fn test_prepare_pay_payment_request_success_sets_contact_payment_reference() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Incoming,
        PaymentRequestState::Pending,
    );
    let requester = req.node_id.clone().unwrap();

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |id| {
            assert_eq!(id, req_id);
            Ok(Some(req.clone()))
        });

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.pocket
        .expect_prepare_send()
        .times(1)
        .returning(|amount, _infos| {
            assert_eq!(amount, Amount::from(42));
            Ok(Default::default())
        });

    let wlt = wallet(ctx).await;

    let summary = wlt
        .read()
        .await
        .prepare_pay_payment_request(req_id)
        .await
        .unwrap();

    assert_eq!(summary.ptype, PaymentType::PaymentRequest);

    let binding = wlt.read().await;
    let p = binding.current_payments.take(summary.request_id).unwrap();

    match &p.ptype {
        WalletPaymentType::PaymentRequest {
            node_id,
            payment_request_id,
        } => {
            assert_eq!(node_id, &requester);
            assert_eq!(payment_request_id, &Some(req_id));
        }
        _ => panic!("unexpected payment type"),
    }

    assert_eq!(p.memo, Some("payment request memo".to_string()));
}

#[tokio::test]
async fn test_receive_proofs_stores_incoming_tx_for_wallet_mint() {
    let mut ctx = wallet_ctx();
    let tx_id = Uuid::new_v4();
    let ys = vec![test_cashu_pubkey(10)];

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.client
        .expect_mint_url()
        .times(3)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    ctx.pocket.expect_receive_proofs().times(1).returning(
        move |_client, _infos, proofs, _swap_config| {
            assert!(proofs.is_empty());
            Ok((Amount::ZERO, ys.clone(), None))
        },
    );

    ctx.tx_repo.expect_store_tx().times(1).returning(move |tx| {
        assert_eq!(tx.direction, TransactionDirection::Incoming);
        assert_eq!(tx.amount, Amount::ZERO);
        assert_eq!(tx.fees.swap, Amount::ZERO);
        assert_eq!(tx.fees.melt, Amount::ZERO);
        assert_eq!(tx.fees.network, Amount::ZERO);
        assert_eq!(tx.unit, CurrencyUnit::Sat);
        assert_eq!(tx.tstamp, 123);
        assert_eq!(tx.memo, Some("memo".to_string()));
        Ok((tx_id, true))
    });

    let wlt = wallet(ctx).await;

    let res = wlt
        .read()
        .await
        .receive_proofs(
            vec![],
            CurrencyUnit::Sat,
            url::Url::from_str("https://mint.example").unwrap(),
            123,
            Some("memo".to_string()),
            PaymentType::Token,
            TransactionStatus::Settled,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(res, tx_id);
}

#[tokio::test]
async fn test_delete_shuts_down_and_deletes_repositories() {
    let mut ctx = wallet_ctx();

    ctx.nostr_transport
        .expect_shutdown()
        .times(1)
        .returning(|| ());

    ctx.pocket.expect_delete().times(1).returning(|| Ok(()));

    ctx.tx_repo
        .expect_delete_repo()
        .times(1)
        .returning(|| Ok(()));

    ctx.nostr_repo
        .expect_delete_repo()
        .times(1)
        .returning(|| Ok(()));

    ctx.contact_repo
        .expect_delete_repo()
        .times(1)
        .returning(|| Ok(()));

    ctx.payment_request_repo
        .expect_delete_repo()
        .times(1)
        .returning(|| Ok(()));

    let wlt = wallet(ctx).await;

    wlt.read().await.delete().await.unwrap();
}

fn record_stored_payment_requests(
    ctx: &mut MockWalletCtx,
) -> tokio::sync::mpsc::UnboundedReceiver<Uuid> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    ctx.payment_request_repo
        .expect_add_payment_request()
        .returning(move |stored| {
            let _ = tx.send(stored.id);
            Ok(())
        });
    rx
}

fn contact_payment_request_event(
    id: Uuid,
    sender: nostr::key::PublicKey,
) -> bcr_wallet_transport::NostrWalletEvent {
    bcr_wallet_transport::NostrWalletEvent::ContactPaymentRequest {
        sender,
        payload: ContactPaymentRequestPayload {
            id,
            sender: node_id(NODE_ID_1),
            amount: Amount::from(1),
            unit: CurrencyUnit::Sat,
            memo: None,
            created_at: 123,
            mint: cashu::MintUrl::from_str("https://mint.example").unwrap(),
            deadline: None,
        },
        event_id: EventId::from_byte_array([1u8; 32]),
    }
}

fn publish_sentinel_payment_request(channel: &NostrEventChannel) -> Uuid {
    let id = Uuid::new_v4();
    channel.publish(contact_payment_request_event(id, node_id(NODE_ID_1).npub()));
    id
}

async fn assert_only_sentinel_processed(
    channel: &NostrEventChannel,
    mut stored: tokio::sync::mpsc::UnboundedReceiver<Uuid>,
) {
    let sentinel = publish_sentinel_payment_request(channel);
    let first = tokio::time::timeout(Duration::from_secs(1), stored.recv())
        .await
        .expect("listener should survive the forged event and process the sentinel")
        .expect("stored channel open");
    assert_eq!(first, sentinel, "forged event must not be stored");
}

#[tokio::test]
async fn test_start_nostr_event_listener_contact_payment() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let tx_id = Uuid::new_v4();
    let sender = node_id(NODE_ID_1);
    let sender_for_tx = sender.clone();
    let tx_id_for_store = tx_id;
    let tx_id_for_state = tx_id;
    let (processed_tx, processed_rx) = tokio::sync::oneshot::channel();
    let (marked_paid_tx, marked_paid_rx) = tokio::sync::oneshot::channel();

    let nostr_event_channel = ctx.nostr_event_channel.clone();

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://mint.example").unwrap());
    let ys = vec![test_cashu_pubkey(10)];
    let (_info, _keyset, paid_proofs) =
        test_keyset_and_proofs(&[Amount::from(32), Amount::from(8), Amount::from(2)]);
    ctx.pocket.expect_receive_proofs().times(1).returning(
        move |_client, _infos, proofs, _swap_config| {
            assert_eq!(proofs.len(), 3);
            Ok((Amount::from(42), ys.clone(), None))
        },
    );
    ctx.tx_repo.expect_load_tx().returning(|id| {
        Err(bcr_wallet_persistence::error::Error::TransactionNotFound(
            id,
        ))
    });
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .return_once(move |tx| {
            assert_eq!(tx.direction, TransactionDirection::Incoming);
            assert_eq!(tx.amount, Amount::from(42));
            assert_eq!(tx.unit, CurrencyUnit::Sat);
            assert_eq!(tx.memo, Some("payment request memo".to_string()));
            assert_eq!(tx.payment_type, PaymentType::PaymentRequest);
            assert_eq!(tx.status, TransactionStatus::Settled);
            assert_eq!(tx.payment_request_id, Some(req_id));
            assert_eq!(tx.contact_node_id, Some(sender_for_tx));
            processed_tx.send(()).expect("test receiver still alive");
            Ok((tx_id_for_store, true))
        });

    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Outgoing,
        PaymentRequestState::Pending,
    );
    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .return_once(move |_| Ok(Some(req)));
    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .times(1)
        .return_once(move |id, transition| {
            assert_eq!(id, req_id);
            assert_eq!(
                transition.target_state,
                PaymentRequestState::Paid {
                    tx_id: tx_id_for_state
                }
            );
            assert_eq!(transition.actor, Some(node_id(NODE_ID_1)));
            assert_eq!(
                transition.origin,
                PaymentRequestActionOrigin::Remote {
                    event_id: EventId::from_byte_array([0u8; 32]).to_string()
                }
            );
            marked_paid_tx.send(()).expect("test receiver still alive");
            Ok(PaymentRequestTransitionOutcome::Applied)
        });

    let wlt = wallet(ctx).await;
    wlt.read().await.start_nostr_listener(None).await;

    let payload = ContactPaymentPayload {
        payment_request_id: Some(req_id),
        sender,
        proofs: paid_proofs,
        unit: CurrencyUnit::Sat,
        memo: Some("payment request memo".to_string()),
        created_at: 123,
        mint: cashu::MintUrl::from_str("https://mint.example").unwrap(),
    };

    nostr_event_channel.publish(bcr_wallet_transport::NostrWalletEvent::ContactPayment {
        sender: node_id(NODE_ID_1).npub(),
        payload,
        event_id: EventId::from_byte_array([0u8; 32]),
    });

    tokio::time::timeout(Duration::from_secs(1), processed_rx)
        .await
        .expect("contact payment event should be processed")
        .expect("contact payment processing signal should be sent");
    tokio::time::timeout(Duration::from_secs(1), marked_paid_rx)
        .await
        .expect("payment request should be marked as paid")
        .expect("paid-state signal should be sent");
}

async fn listener_pays_request(
    stored: Option<PaymentRequest>,
    paid: &[Amount],
    sender: NodeId,
) -> (usize, usize) {
    let (_info, _keyset, paid_proofs) = test_keyset_and_proofs(paid);
    let mut ctx = wallet_ctx();
    let req_id = stored.as_ref().map(|r| r.id).unwrap_or_else(Uuid::new_v4);
    let nostr_event_channel = ctx.nostr_event_channel.clone();
    let receives = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (looked_up_tx, looked_up_rx) = tokio::sync::oneshot::channel();

    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://mint.example").unwrap());
    let receives_cb = receives.clone();
    ctx.pocket
        .expect_receive_proofs()
        .returning(move |_, _, _, _| {
            receives_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok((Amount::ZERO, vec![test_cashu_pubkey(10)], None))
        });
    ctx.tx_repo.expect_load_tx().returning(|id| {
        Err(bcr_wallet_persistence::error::Error::TransactionNotFound(
            id,
        ))
    });
    ctx.tx_repo
        .expect_store_tx()
        .returning(|_| Ok((Uuid::new_v4(), true)));
    ctx.payment_request_repo
        .expect_get_payment_request()
        .return_once(move |_| {
            looked_up_tx.send(()).expect("test receiver still alive");
            Ok(stored)
        });
    let writes_cb = writes.clone();
    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .returning(move |_, _| {
            writes_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(PaymentRequestTransitionOutcome::Applied)
        });

    let wlt = wallet(ctx).await;
    wlt.read().await.start_nostr_listener(None).await;

    nostr_event_channel.publish(bcr_wallet_transport::NostrWalletEvent::ContactPayment {
        sender: sender.npub(),
        payload: ContactPaymentPayload {
            payment_request_id: Some(req_id),
            sender,
            proofs: paid_proofs,
            unit: CurrencyUnit::Sat,
            memo: None,
            created_at: 123,
            mint: cashu::MintUrl::from_str("https://mint.example").unwrap(),
        },
        event_id: EventId::from_byte_array([1u8; 32]),
    });

    tokio::time::timeout(Duration::from_secs(1), looked_up_rx)
        .await
        .expect("payment request should be looked up")
        .expect("lookup signal should be sent");
    tokio::time::sleep(Duration::from_millis(50)).await;
    (
        receives.load(std::sync::atomic::Ordering::SeqCst),
        writes.load(std::sync::atomic::Ordering::SeqCst),
    )
}

#[tokio::test]
async fn test_nostr_event_listener_payment_request_unknown_still_received() {
    assert_eq!(
        listener_pays_request(
            None,
            &[Amount::from(32), Amount::from(8), Amount::from(2)],
            node_id(NODE_ID_1)
        )
        .await,
        (1, 0)
    );
}

#[tokio::test]
async fn test_nostr_event_listener_payment_request_incoming_not_marked() {
    let req = payment_request_with(
        Uuid::new_v4(),
        PaymentRequestDirection::Incoming,
        PaymentRequestState::Pending,
    );
    assert_eq!(
        listener_pays_request(
            Some(req),
            &[Amount::from(32), Amount::from(8), Amount::from(2)],
            node_id(NODE_ID_1)
        )
        .await,
        (1, 0)
    );
}

#[tokio::test]
async fn test_nostr_event_listener_payment_request_already_paid_kept() {
    let req = payment_request_with(
        Uuid::new_v4(),
        PaymentRequestDirection::Outgoing,
        PaymentRequestState::Paid {
            tx_id: Uuid::new_v4(),
        },
    );
    assert_eq!(
        listener_pays_request(
            Some(req),
            &[Amount::from(32), Amount::from(8), Amount::from(2)],
            node_id(NODE_ID_1)
        )
        .await,
        (1, 0)
    );
}

#[tokio::test]
async fn test_nostr_event_listener_payment_request_underpaid_not_marked() {
    let req = payment_request_with(
        Uuid::new_v4(),
        PaymentRequestDirection::Outgoing,
        PaymentRequestState::Pending,
    );
    let paid = [Amount::from(32), Amount::from(8)];
    assert_eq!(
        listener_pays_request(Some(req), &paid, node_id(NODE_ID_1)).await,
        (1, 0)
    );
}

#[tokio::test]
async fn test_nostr_event_listener_payment_request_wrong_sender_not_marked() {
    let req = payment_request_with(
        Uuid::new_v4(),
        PaymentRequestDirection::Outgoing,
        PaymentRequestState::Pending,
    );
    assert_eq!(
        listener_pays_request(Some(req), &[Amount::from(64)], node_id(NODE_ID_2)).await,
        (1, 0)
    );
}

#[tokio::test]
async fn test_nostr_event_listener_payment_request_shared_any_sender_marked() {
    let mut req = payment_request_with(
        Uuid::new_v4(),
        PaymentRequestDirection::Outgoing,
        PaymentRequestState::Pending,
    );
    req.node_id = None;
    assert_eq!(
        listener_pays_request(Some(req), &[Amount::from(64)], node_id(NODE_ID_2)).await,
        (1, 1)
    );
}

#[tokio::test]
async fn test_nostr_event_listener_payment_request_outgoing_pending_marked() {
    let req = payment_request_with(
        Uuid::new_v4(),
        PaymentRequestDirection::Outgoing,
        PaymentRequestState::Pending,
    );
    assert_eq!(
        listener_pays_request(
            Some(req),
            &[Amount::from(32), Amount::from(8), Amount::from(2)],
            node_id(NODE_ID_1)
        )
        .await,
        (1, 1)
    );
}

#[tokio::test]
async fn test_start_nostr_event_listener_contact_payment_request() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let sender = node_id(NODE_ID_1);
    let sender_for_assert = sender.clone();
    let (stored_tx, stored_rx) = tokio::sync::oneshot::channel();

    let nostr_event_channel = ctx.nostr_event_channel.clone();

    ctx.payment_request_repo
        .expect_add_payment_request()
        .times(1)
        .return_once(move |stored| {
            assert_eq!(stored.id, req_id);
            assert_eq!(stored.node_id, Some(sender_for_assert));
            assert_eq!(stored.amount, Amount::from(42));
            assert_eq!(stored.unit, CurrencyUnit::Sat);
            assert_eq!(stored.description, Some("payment request memo".to_string()));
            assert_eq!(stored.direction, PaymentRequestDirection::Incoming);
            assert_eq!(stored.state, PaymentRequestState::Pending);

            stored_tx.send(()).expect("test receiver still alive");
            Ok(())
        });

    let wlt = wallet(ctx).await;
    wlt.read().await.start_nostr_listener(None).await;

    let payload = ContactPaymentRequestPayload {
        id: req_id,
        sender,
        amount: Amount::from(42),
        unit: CurrencyUnit::Sat,
        memo: Some("payment request memo".to_string()),
        created_at: 123,
        mint: cashu::MintUrl::from_str("https://mint.example").unwrap(),
        deadline: None,
    };

    nostr_event_channel.publish(
        bcr_wallet_transport::NostrWalletEvent::ContactPaymentRequest {
            sender: node_id(NODE_ID_1).npub(),
            payload,
            event_id: EventId::from_byte_array([0u8; 32]),
        },
    );

    tokio::time::timeout(Duration::from_secs(1), stored_rx)
        .await
        .expect("contact payment request event should be processed")
        .expect("payment-request storage signal should be sent");
}

#[tokio::test]
async fn test_start_nostr_event_listener_rejects_forged_sender_on_contact_payment() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let nostr_event_channel = ctx.nostr_event_channel.clone();
    let stored = record_stored_payment_requests(&mut ctx);
    let wlt = wallet(ctx).await;
    wlt.read().await.start_nostr_listener(None).await;

    let payload = ContactPaymentPayload {
        payment_request_id: Some(req_id),
        sender: node_id(NODE_ID_1),
        proofs: vec![],
        unit: CurrencyUnit::Sat,
        memo: None,
        created_at: 123,
        mint: cashu::MintUrl::from_str("https://mint.example").unwrap(),
    };

    nostr_event_channel.publish(bcr_wallet_transport::NostrWalletEvent::ContactPayment {
        sender: node_id(NODE_ID_2).npub(),
        payload,
        event_id: EventId::from_byte_array([0u8; 32]),
    });

    assert_only_sentinel_processed(&nostr_event_channel, stored).await;
}

#[tokio::test]
async fn test_start_nostr_event_listener_rejects_forged_sender_on_contact_payment_request() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let nostr_event_channel = ctx.nostr_event_channel.clone();
    let stored = record_stored_payment_requests(&mut ctx);
    let wlt = wallet(ctx).await;
    wlt.read().await.start_nostr_listener(None).await;

    let payload = ContactPaymentRequestPayload {
        id: req_id,
        sender: node_id(NODE_ID_1),
        amount: Amount::from(42),
        unit: CurrencyUnit::Sat,
        memo: None,
        created_at: 123,
        mint: cashu::MintUrl::from_str("https://mint.example").unwrap(),
        deadline: None,
    };

    nostr_event_channel.publish(
        bcr_wallet_transport::NostrWalletEvent::ContactPaymentRequest {
            sender: node_id(NODE_ID_2).npub(),
            payload,
            event_id: EventId::from_byte_array([0u8; 32]),
        },
    );

    assert_only_sentinel_processed(&nostr_event_channel, stored).await;
}

#[tokio::test]
async fn test_payment_request_action_cancel_is_applied_for_matching_counterparty() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let actor = node_id(NODE_ID_1);
    let (applied_tx, applied_rx) = tokio::sync::oneshot::channel();
    let nostr_event_channel = ctx.nostr_event_channel.clone();

    ctx.payment_request_repo
        .expect_apply_remote_payment_request_transition()
        .times(1)
        .return_once(move |id, counterparty, direction, transition| {
            assert_eq!(id, req_id);
            assert_eq!(counterparty, node_id(NODE_ID_1));
            assert_eq!(direction, PaymentRequestDirection::Incoming);
            assert_eq!(transition.target_state, PaymentRequestState::Canceled);
            assert_eq!(transition.actor, Some(node_id(NODE_ID_1)));
            assert_eq!(transition.at, 123);
            assert_eq!(
                transition.origin,
                PaymentRequestActionOrigin::Remote {
                    event_id: EventId::from_byte_array([0u8; 32]).to_string()
                }
            );
            assert_eq!(transition.reason, Some("no longer needed".to_string()));
            applied_tx.send(()).expect("test receiver still alive");
            Ok(Some(PaymentRequestTransitionOutcome::Applied))
        });

    let wlt = wallet(ctx).await;
    wlt.read().await.start_nostr_listener(None).await;

    let payload = PaymentRequestActionPayload {
        payment_request_id: req_id,
        action: PaymentRequestActionKind::Cancel,
        actor: actor.clone(),
        acted_at: 123,
        reason: Some("no longer needed".to_string()),
    };
    nostr_event_channel.publish(
        bcr_wallet_transport::NostrWalletEvent::PaymentRequestAction {
            sender: actor.npub(),
            payload,
            event_id: EventId::from_byte_array([0u8; 32]),
        },
    );

    tokio::time::timeout(Duration::from_secs(1), applied_rx)
        .await
        .expect("payment request action should be processed")
        .expect("applied signal should be sent");
}

#[tokio::test]
async fn test_apply_remote_payment_request_action_reports_whether_a_request_was_updated() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let actor = node_id(NODE_ID_1);
    let mut outcomes = vec![Some(PaymentRequestTransitionOutcome::Applied), None];
    ctx.payment_request_repo
        .expect_apply_remote_payment_request_transition()
        .times(2)
        .returning(move |_, _, _, _| Ok(outcomes.pop().flatten()));
    let wlt = wallet(ctx).await;
    let payload = PaymentRequestActionPayload {
        payment_request_id: req_id,
        action: PaymentRequestActionKind::Cancel,
        actor: actor.clone(),
        acted_at: 123,
        reason: None,
    };
    let event_id = EventId::from_byte_array([0u8; 32]);
    let apply = |sender| {
        let wlt = wlt.clone();
        let payload = payload.clone();
        async move {
            wlt.read()
                .await
                .apply_remote_payment_request_action(payload, event_id, sender)
                .await
                .unwrap()
        }
    };

    assert!(!apply(node_id(NODE_ID_2).npub()).await);
    assert!(!apply(actor.npub()).await);
    assert!(apply(actor.npub()).await);
}

#[tokio::test]
async fn test_handle_payment_request_event_notifies_stored_or_known_requests_only() {
    let mut ctx = wallet_ctx();
    let mut results = vec![
        Err(
            bcr_wallet_persistence::error::Error::PaymentRequestNotFound(
                "store failed".to_string(),
            ),
        ),
        Err(bcr_wallet_persistence::error::Error::PaymentRequestAlreadyExists("known".to_string())),
        Ok(()),
    ];
    ctx.payment_request_repo
        .expect_add_payment_request()
        .times(3)
        .returning(move |_| results.pop().unwrap());
    let wlt = wallet(ctx).await;
    let wlt = wlt.read().await;
    let id = Uuid::new_v4();
    let authentic = || contact_payment_request_event(id, node_id(NODE_ID_1).npub());

    assert_eq!(
        wlt.handle_payment_request_event(authentic()).await,
        Some(id)
    );
    assert_eq!(
        wlt.handle_payment_request_event(authentic()).await,
        Some(id)
    );
    assert_eq!(wlt.handle_payment_request_event(authentic()).await, None);
    assert_eq!(
        wlt.handle_payment_request_event(contact_payment_request_event(
            id,
            node_id(NODE_ID_2).npub()
        ))
        .await,
        None
    );
}

#[tokio::test]
async fn test_handle_payment_request_event_notifies_visible_actions_only() {
    let mut ctx = wallet_ctx();
    let mut results = vec![
        Err(
            bcr_wallet_persistence::error::Error::PaymentRequestNotFound(
                "store failed".to_string(),
            ),
        ),
        Ok(None),
        Ok(Some(PaymentRequestTransitionOutcome::AlreadyApplied)),
    ];
    ctx.payment_request_repo
        .expect_apply_remote_payment_request_transition()
        .times(3)
        .returning(move |_, _, _, _| results.pop().unwrap());
    let wlt = wallet(ctx).await;
    let wlt = wlt.read().await;
    let id = Uuid::new_v4();
    let action = || bcr_wallet_transport::NostrWalletEvent::PaymentRequestAction {
        sender: node_id(NODE_ID_1).npub(),
        payload: PaymentRequestActionPayload {
            payment_request_id: id,
            action: PaymentRequestActionKind::Reject,
            actor: node_id(NODE_ID_1),
            acted_at: 123,
            reason: None,
        },
        event_id: EventId::from_byte_array([0u8; 32]),
    };

    assert_eq!(wlt.handle_payment_request_event(action()).await, Some(id));
    assert_eq!(wlt.handle_payment_request_event(action()).await, None);
    assert_eq!(wlt.handle_payment_request_event(action()).await, None);
    assert_eq!(
        wlt.handle_payment_request_event(bcr_wallet_transport::NostrWalletEvent::ContactPayment {
            sender: node_id(NODE_ID_1).npub(),
            payload: ContactPaymentPayload {
                payment_request_id: Some(id),
                sender: node_id(NODE_ID_1),
                proofs: vec![],
                unit: CurrencyUnit::Sat,
                memo: None,
                created_at: 123,
                mint: cashu::MintUrl::from_str("https://mint.example").unwrap(),
            },
            event_id: EventId::from_byte_array([0u8; 32]),
        })
        .await,
        None
    );
}

#[tokio::test]
async fn test_cancel_payment_request_looks_up_relays_via_the_contact_and_survives_a_failed_retry_queue()
 {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let req = payment_request_with(
        req_id,
        PaymentRequestDirection::Outgoing,
        PaymentRequestState::Pending,
    );
    let contact_relay = RelayUrl::from_str("wss://contact.example.com").unwrap();
    let mut contact = test_contact();
    contact.nostr_relays = vec![contact_relay.clone()];

    ctx.payment_request_repo
        .expect_get_payment_request()
        .times(1)
        .returning(move |_| Ok(Some(req.clone())));
    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .times(1)
        .returning(|_, _| Ok(PaymentRequestTransitionOutcome::Applied));
    ctx.contact_repo
        .expect_get_contacts_by_node_id()
        .times(1)
        .returning(move |_| Ok(vec![contact.clone()]));
    ctx.nostr_transport.expect_relays().return_const(vec![]);
    ctx.nostr_transport
        .expect_fetch_relay_list()
        .times(1)
        .returning(move |_, relays| {
            assert_eq!(relays, vec![contact_relay.clone()]);
            Ok(vec![])
        });
    ctx.nostr_transport
        .expect_send_private_msg()
        .times(1)
        .returning(|_, _| {
            Err(bcr_wallet_transport::error::Error::Network(
                "offline".to_string(),
            ))
        });
    ctx.nostr_transport
        .expect_queue_retry_message()
        .times(1)
        .returning(|_, _| {
            Err(bcr_wallet_transport::error::Error::Network(
                "queue unavailable".to_string(),
            ))
        });

    let wlt = wallet(ctx).await;

    wlt.read()
        .await
        .cancel_payment_request(req_id)
        .await
        .unwrap();
}

#[test]
fn test_is_authentic_sender_requires_network_and_seal_signer() {
    let claimed = node_id(NODE_ID_1);
    assert!(is_authentic_sender(
        &claimed,
        &claimed.npub(),
        claimed.network()
    ));
    assert!(!is_authentic_sender(
        &claimed,
        &node_id(NODE_ID_2).npub(),
        claimed.network()
    ));
    assert!(!is_authentic_sender(
        &claimed,
        &claimed.npub(),
        bitcoin::Network::Bitcoin
    ));
}

#[tokio::test]
async fn test_payment_request_action_rejects_forged_actor() {
    let mut ctx = wallet_ctx();
    let req_id = Uuid::new_v4();
    let nostr_event_channel = ctx.nostr_event_channel.clone();
    let stored = record_stored_payment_requests(&mut ctx);
    let wlt = wallet(ctx).await;
    wlt.read().await.start_nostr_listener(None).await;

    let payload = PaymentRequestActionPayload {
        payment_request_id: req_id,
        action: PaymentRequestActionKind::Cancel,
        actor: node_id(NODE_ID_1),
        acted_at: 123,
        reason: None,
    };
    nostr_event_channel.publish(
        bcr_wallet_transport::NostrWalletEvent::PaymentRequestAction {
            sender: node_id(NODE_ID_2).npub(),
            payload,
            event_id: EventId::from_byte_array([0u8; 32]),
        },
    );

    assert_only_sentinel_processed(&nostr_event_channel, stored).await;
}

#[tokio::test]
async fn test_reject_payment_request_queues_retry_on_any_send_error() {
    let send_errors = [
        bcr_wallet_transport::error::Error::NostrSendPrivateMsg(EventId::from_byte_array(
            [0u8; 32],
        )),
        bcr_wallet_transport::error::Error::Network(
            "all relays failed to accept the event".to_string(),
        ),
    ];
    for send_error in send_errors {
        let mut ctx = wallet_ctx();
        let req_id = Uuid::new_v4();
        let req = payment_request_with(
            req_id,
            PaymentRequestDirection::Incoming,
            PaymentRequestState::Pending,
        );

        ctx.payment_request_repo
            .expect_get_payment_request()
            .times(1)
            .returning(move |_| Ok(Some(req.clone())));
        ctx.payment_request_repo
            .expect_apply_payment_request_transition()
            .times(1)
            .returning(|_, _| Ok(PaymentRequestTransitionOutcome::Applied));
        ctx.contact_repo
            .expect_get_contacts_by_node_id()
            .times(1)
            .returning(|_| Ok(vec![]));
        ctx.nostr_transport
            .expect_relays()
            .return_const(Vec::<RelayUrl>::new());
        ctx.nostr_transport
            .expect_fetch_relay_list()
            .times(1)
            .returning(|_, _| Ok(vec![]));
        ctx.nostr_transport
            .expect_send_private_msg()
            .times(1)
            .return_once(move |_target, _payload| Err(send_error));
        ctx.nostr_transport
            .expect_queue_retry_message()
            .times(1)
            .returning(|_recipient, _payload| Ok(()));

        let wlt = wallet(ctx).await;

        wlt.read()
            .await
            .reject_payment_request(req_id)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn test_online_exchange_returns_input_if_alpha_is_wallet_mint() {
    let mut ctx = wallet_ctx();

    ctx.client
        .expect_mint_url()
        .times(1)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    let wlt = wallet(ctx).await;

    let alpha_client = MockClowderMintConnector::new();
    let alpha_url = url::Url::from_str("https://mint.example").unwrap();

    let guard = wlt.read().await;
    let (res, hash_lock) = guard
        .online_exchange(
            &guard.pockets.default_slot(),
            vec![],
            alpha_url,
            Arc::new(alpha_client),
            vec![],
            123,
        )
        .await
        .unwrap();

    assert!(res.is_empty());
    assert!(hash_lock.is_none());
}

#[tokio::test]
async fn test_receive_token_errors_on_invalid_intermint_clowder_path() {
    let mut ctx = wallet_ctx();

    let token_mint = url::Url::from_str("https://other-mint.example").unwrap();

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.client
        .expect_mint_url()
        .times(1)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    ctx.client
        .expect_post_clowder_path()
        .times(1)
        .withf({
            let token_mint = token_mint.clone();
            move |mint| *mint == token_mint
        })
        .returning(|mint| {
            Ok(wire_clowder::ConnectedMintsResponse {
                mints: vec![wire_clowder::ConnectedMintResponse {
                    mint,
                    clowder: url::Url::from_str("https://clowder.example").unwrap(),
                    node_id: test_pub_key(),
                }],
            })
        });

    let wlt = wallet(ctx).await;

    let token = Token::new_bitcr(
        to_mint_url(&token_mint),
        vec![],
        Some("intermint token".to_string()),
        CurrencyUnit::Sat,
    );

    let err = wlt
        .read()
        .await
        .receive_token(token, 123)
        .await
        .unwrap_err();

    match err {
        Error::InvalidClowderPath => {}
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_receive_token_v4_same_mint_success() {
    let mut ctx = wallet_ctx();

    let tx_id = Uuid::new_v4();
    let mint_url = url::Url::from_str("https://mint.example").unwrap();

    let (info, _keyset, proofs) = test_keyset_and_proofs(&[Amount::from(8), Amount::from(16)]);
    let k_infos = HashMap::from([(info.id, info.clone())]);

    let expected_ys: Vec<_> = proofs
        .iter()
        .map(|p| p.y().expect("valid proof y"))
        .collect();

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(move || Ok(k_infos.values().cloned().collect()));

    ctx.client
        .expect_mint_url()
        .times(4)
        .return_const(mint_url.clone());

    ctx.pocket.expect_receive_proofs().times(1).return_once(
        move |_client, keysets_info, received_proofs, _swap_config| {
            assert!(keysets_info.contains_key(&info.id));
            assert_eq!(received_proofs.len(), 2);
            assert_eq!(received_proofs.total_amount().unwrap(), Amount::from(24));
            Ok((Amount::from(24), expected_ys, None))
        },
    );
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .return_once(move |tx| {
            assert_eq!(tx.direction, TransactionDirection::Incoming);
            assert_eq!(tx.amount, Amount::from(24));
            assert_eq!(tx.fees.swap, Amount::ZERO);
            assert_eq!(tx.fees.melt, Amount::ZERO);
            assert_eq!(tx.fees.network, Amount::ZERO);
            assert_eq!(tx.unit, CurrencyUnit::Sat);
            assert_eq!(tx.tstamp, 123);
            assert_eq!(tx.memo, Some("token memo".to_string()));
            assert_eq!(tx.payment_type, PaymentType::Token);
            assert_eq!(tx.status, TransactionStatus::Settled);
            Ok((tx_id, true))
        });

    let token = Token::new_bitcr(
        to_mint_url(&mint_url),
        proofs.into_iter().map(|p| p.try_into().unwrap()).collect(),
        Some("token memo".to_string()),
        CurrencyUnit::Sat,
    );

    let wlt = wallet(ctx).await;

    let res = wlt.read().await.receive_token(token, 123).await.unwrap();

    assert_eq!(res, tx_id);
}

#[tokio::test]
async fn test_receive_token_v5_same_mint_success() {
    let mut ctx = wallet_ctx();

    let tx_id = Uuid::new_v4();
    let mint_url = url::Url::from_str("https://mint.example").unwrap();

    let (info, _keyset, proofs) = test_keyset_and_proofs(&[Amount::from(8), Amount::from(16)]);
    let k_infos = HashMap::from([(info.id, info.clone())]);

    let expected_ys: Vec<_> = proofs
        .iter()
        .map(|p| p.y().expect("valid proof y"))
        .collect();

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(move || Ok(k_infos.values().cloned().collect()));

    ctx.client
        .expect_mint_url()
        .times(5)
        .return_const(mint_url.clone());

    ctx.pocket.expect_receive_proofs().times(1).return_once(
        move |_client, keysets_info, received_proofs, _swap_config| {
            assert!(keysets_info.contains_key(&info.id));
            assert_eq!(received_proofs.len(), 2);
            assert_eq!(received_proofs.total_amount().unwrap(), Amount::from(24));
            Ok((Amount::from(24), expected_ys, None))
        },
    );
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .return_once(move |tx| {
            assert_eq!(tx.direction, TransactionDirection::Incoming);
            assert_eq!(tx.amount, Amount::from(24));
            assert_eq!(tx.fees.swap, Amount::ZERO);
            assert_eq!(tx.fees.melt, Amount::ZERO);
            assert_eq!(tx.fees.network, Amount::ZERO);
            assert_eq!(tx.unit, CurrencyUnit::Sat);
            assert_eq!(tx.tstamp, 123);
            assert_eq!(tx.memo, Some("token memo".to_string()));
            assert_eq!(tx.payment_type, PaymentType::Token);
            assert_eq!(tx.status, TransactionStatus::Settled);
            Ok((tx_id, true))
        });

    let token = Token::BitcrV5(
        BitcrTokenV5::new(
            NodeId::new(test_pub_key(), bitcoin::Network::Testnet),
            CurrencyUnit::Sat,
            proofs.into_iter().map(|p| p.try_into().unwrap()).collect(),
        )
        .with_memo("token memo".to_string()),
    );

    let wlt = wallet(ctx).await;

    let res = wlt.read().await.receive_token(token, 123).await.unwrap();

    assert_eq!(res, tx_id);
}

#[tokio::test]
async fn test_online_exchange_success_with_valid_proofs() {
    let mut ctx = wallet_ctx();

    let wallet_mint = url::Url::from_str("https://wallet-mint.example").unwrap();
    let alpha_mint = url::Url::from_str("https://alpha-mint.example").unwrap();
    let alpha_beta_url = url::Url::from_str("https://alpha-beta.example").unwrap();

    let (info, alpha_keyset) = core_tests::generate_random_ecash_keyset();
    let kid = info.id;
    let k_infos = test_kinfos(info);
    let alpha_proofs = core_tests::generate_random_ecash_proofs(&alpha_keyset, &[Amount::from(8)]);

    let mut alpha_client = MockClowderMintConnector::new();
    let mut alpha_beta = MockClowderMintConnector::new();
    setup_attestation_mock(&mut alpha_beta);

    ctx.client
        .expect_mint_url()
        .times(1)
        .return_const(wallet_mint.clone());

    ctx.client
        .expect_post_online_exchange()
        .times(1)
        .withf(|locked_proofs, exchange_path| locked_proofs.len() == 1 && exchange_path.len() == 3)
        .returning(|locked_proofs, _exchange_path| Ok(locked_proofs));

    let url_clone = alpha_beta_url.clone();
    alpha_client
        .expect_get_clowder_betas()
        .times(1)
        .returning(move || {
            Ok(vec![ClowderBeta {
                url: url_clone.clone(),
                clowder_id: bcr_common::core::generate_random_keypair().public_key(),
            }])
        });

    alpha_client
        .expect_get_mint_keysets()
        .times(1)
        .returning(move || Ok(k_infos.values().cloned().collect()));
    let alpha_keyset_for_lookup = alpha_keyset.clone();
    alpha_client
        .expect_get_mint_keyset()
        .times(1)
        .with(mockall::predicate::eq(kid))
        .returning(move |_| {
            Ok(bcr_wallet_core::util::to_keyset(
                &alpha_keyset_for_lookup,
                None,
            ))
        });

    let alpha_keyset_for_lock = alpha_keyset.clone();
    ctx.pocket
        .expect_lock_exchange()
        .times(1)
        .returning(move |record, _, _, _, _| {
            assert!(record.locked_proofs.is_none());
            Ok(core_tests::generate_random_ecash_proofs(
                &alpha_keyset_for_lock,
                &[Amount::from(8)],
            ))
        });
    ctx.pocket.expect_delete_exchange_record().times(0);

    let mut wlt = wallet(ctx).await;

    let arc_alpha_beta = Arc::new(alpha_beta);
    wlt = wallet_with_betas(
        wlt,
        vec![(test_beta(&alpha_beta_url, 1), arc_alpha_beta.clone())],
    )
    .await;
    wlt.write().await.client_factory = Arc::new(move |url| {
        assert_eq!(
            url,
            url::Url::from_str("https://alpha-beta.example").unwrap()
        );
        arc_alpha_beta.clone()
    });

    let path = vec![
        wire_clowder::ConnectedMintResponse {
            mint: alpha_mint.clone(),
            clowder: url::Url::from_str("https://clowder-alpha.example").unwrap(),
            node_id: test_pub_key(),
        },
        wire_clowder::ConnectedMintResponse {
            mint: wallet_mint.clone(),
            clowder: url::Url::from_str("https://clowder-wallet.example").unwrap(),
            node_id: test_pub_key(),
        },
    ];
    let now = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
    let guard = wlt.read().await;
    let (res, hash_lock) = guard
        .online_exchange(
            &guard.pockets.default_slot(),
            alpha_proofs,
            alpha_mint,
            Arc::new(alpha_client),
            path,
            now,
        )
        .await
        .unwrap();

    assert!(hash_lock.is_some());
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].amount, Amount::from(8));
    assert!(res[0].witness.is_some());
}

fn add_test_dleqs(proofs: &mut [cashu::Proof]) {
    for proof in proofs {
        proof.dleq = Some(cashu::nut12::ProofDleq {
            e: cashu::SecretKey::generate(),
            s: cashu::SecretKey::generate(),
            r: cashu::SecretKey::generate(),
        });
    }
}
fn exchange_locked(
    proofs: Vec<Proof>,
    hash_locks: &[Sha256],
    wallet_pk: secp256k1::PublicKey,
    issuer: secp256k1::PublicKey,
) -> Vec<Proof> {
    exchange_locked_for(proofs, hash_locks, wallet_pk, issuer, 3600)
}

fn exchange_locked_for(
    mut proofs: Vec<Proof>,
    hash_locks: &[Sha256],
    wallet_pk: secp256k1::PublicKey,
    issuer: secp256k1::PublicKey,
    lock_secs: u64,
) -> Vec<Proof> {
    let locktime = time::OffsetDateTime::now_utc().unix_timestamp() as u64 + lock_secs;
    for (proof, hash_lock) in proofs.iter_mut().zip(hash_locks) {
        let htlc =
            htlc::exchange_htlc(*hash_lock, locktime, wallet_pk.into(), issuer.into()).unwrap();
        proof.secret = bcr_common::core::signature::offline_htlc_secret(htlc).unwrap();
    }
    proofs
}

async fn offline_exchange_issuing(
    issue: impl FnOnce(Vec<Proof>, &[Sha256], secp256k1::PublicKey, secp256k1::PublicKey) -> Vec<Proof>
    + Send
    + 'static,
) -> Result<Vec<Proof>> {
    let mut ctx = wallet_ctx();
    ctx.pocket
        .expect_exchange_key()
        .returning(|proofs| crate::pocket::exchange_key(&zero_seed(), proofs));
    let wlt = wallet(ctx).await;

    let (_alpha_info, alpha_keyset) = core_tests::generate_random_ecash_keyset();
    let mut alpha_proofs =
        core_tests::generate_random_ecash_proofs(&alpha_keyset, &[Amount::from(8)]);
    add_test_dleqs(&mut alpha_proofs);

    let (_beta_info, beta_keyset) = core_tests::generate_random_ecash_keyset();
    let mut beta_proofs =
        core_tests::generate_random_ecash_proofs(&beta_keyset, &[Amount::from(8)]);
    add_test_dleqs(&mut beta_proofs);

    let mut substitute = MockClowderMintConnector::new();

    substitute
        .expect_post_offline_exchange()
        .times(1)
        .withf(
            |fingerprints, hash_locks, _wallet_pk, _wallet_signature, substitute_clowder_id| {
                fingerprints.len() == 1
                    && hash_locks.len() == 1
                    && *substitute_clowder_id == test_pub_key()
            },
        )
        .return_once(
            move |_fingerprints,
                  hash_locks,
                  wallet_pk,
                  _wallet_signature,
                  substitute_clowder_id| {
                Ok(issue(
                    beta_proofs,
                    &hash_locks,
                    wallet_pk,
                    substitute_clowder_id,
                ))
            },
        );

    let guard = wlt.read().await;
    guard
        .offline_exchange(
            &guard.pockets.default_slot(),
            &substitute,
            alpha_proofs,
            test_pub_key(),
            test_pub_key(),
            [7u8; 32],
        )
        .await
}

#[tokio::test]
async fn test_offline_exchange_retry_sends_the_same_request() {
    let mut ctx = wallet_ctx();
    ctx.pocket
        .expect_exchange_key()
        .returning(|proofs| crate::pocket::exchange_key(&zero_seed(), proofs));
    let wlt = wallet(ctx).await;

    let (_alpha_info, alpha_keyset) = core_tests::generate_random_ecash_keyset();
    let mut alpha_proofs =
        core_tests::generate_random_ecash_proofs(&alpha_keyset, &[Amount::from(8)]);
    add_test_dleqs(&mut alpha_proofs);

    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = requests.clone();
    let mut substitute = MockClowderMintConnector::new();
    substitute
        .expect_post_offline_exchange()
        .times(2)
        .returning(
            move |_fingerprints,
                  _hash_locks,
                  wallet_pk,
                  wallet_signature,
                  _substitute_clowder_id| {
                seen.lock().unwrap().push((wallet_pk, wallet_signature));
                Ok(vec![])
            },
        );

    for _ in 0..2 {
        let guard = wlt.read().await;
        let _ = guard
            .offline_exchange(
                &guard.pockets.default_slot(),
                &substitute,
                alpha_proofs.clone(),
                test_pub_key(),
                test_pub_key(),
                [7u8; 32],
            )
            .await;
    }

    let requests = requests.lock().unwrap();
    assert_eq!(requests[0], requests[1]);
}

#[tokio::test]
async fn test_offline_exchange_success_with_valid_proofs() {
    let res = offline_exchange_issuing(exchange_locked).await.unwrap();

    assert_eq!(res.len(), 1);
    assert_eq!(res[0].amount, Amount::from(8));

    assert!(res[0].witness.is_some());
}

#[tokio::test]
async fn test_offline_exchange_rejects_proofs_another_key_can_refund() {
    let res = offline_exchange_issuing(|proofs, hash_locks, wallet_pk, _issuer| {
        exchange_locked(proofs, hash_locks, wallet_pk, test_other_pub_key())
    })
    .await;
    assert!(matches!(res, Err(Error::Swap(_))));
}

#[tokio::test]
async fn test_offline_exchange_rejects_proofs_without_the_offline_tag() {
    let res = offline_exchange_issuing(|mut proofs, hash_locks, wallet_pk, issuer| {
        let locktime = time::OffsetDateTime::now_utc().unix_timestamp() as u64 + 3600;
        for (proof, hash_lock) in proofs.iter_mut().zip(hash_locks) {
            let htlc =
                htlc::exchange_htlc(*hash_lock, locktime, wallet_pk.into(), issuer.into()).unwrap();
            proof.secret = htlc.try_into().unwrap();
        }
        proofs
    })
    .await;
    assert!(matches!(res, Err(Error::Swap(_))));
}

#[tokio::test]
async fn test_create_shareable_remote_payment_request_can_be_prepared() {
    let mut ctx = wallet_ctx();

    ctx.client
        .expect_mint_url()
        .times(1)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.pocket
        .expect_prepare_send()
        .times(1)
        .returning(|amount, _infos| {
            assert_eq!(amount, Amount::from(42));
            Ok(Default::default())
        });

    ctx.payment_request_repo
        .expect_add_payment_request()
        .times(1)
        .returning(|_| Ok(()));

    let wlt = wallet(ctx).await;

    let (_, shared_request) = wlt
        .read()
        .await
        .create_shareable_remote_payment_request(
            Amount::from(42),
            CurrencyUnit::Sat,
            Some("shared request memo".to_string()),
        )
        .await
        .unwrap();

    assert!(!shared_request.is_empty());

    let summary = wlt
        .read()
        .await
        .prepare_pay_shared_payment_request(shared_request)
        .await
        .unwrap();

    assert_eq!(summary.ptype, PaymentType::PaymentRequest);
}

#[tokio::test]
async fn test_prepare_pay_shared_payment_request_sets_payment_reference() {
    let mut ctx = wallet_ctx();
    let expected_node_id = NodeId::new(test_pub_key(), bitcoin::Network::Testnet);

    ctx.client
        .expect_mint_url()
        .times(1)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.pocket
        .expect_prepare_send()
        .times(1)
        .returning(|amount, _infos| {
            assert_eq!(amount, Amount::from(42));
            Ok(Default::default())
        });

    ctx.payment_request_repo
        .expect_add_payment_request()
        .times(1)
        .returning(|_| Ok(()));

    let wlt = wallet(ctx).await;

    let (shared_request_id, shared_request) = wlt
        .read()
        .await
        .create_shareable_remote_payment_request(
            Amount::from(42),
            CurrencyUnit::Sat,
            Some("shared request memo".to_string()),
        )
        .await
        .unwrap();

    let summary = wlt
        .read()
        .await
        .prepare_pay_shared_payment_request(shared_request)
        .await
        .unwrap();

    assert_eq!(summary.ptype, PaymentType::PaymentRequest);

    let wallet_guard = wlt.read().await;
    let payment = wallet_guard
        .current_payments
        .take(summary.request_id)
        .expect("payment reference is set");

    assert_eq!(payment.unit, CurrencyUnit::Sat);
    assert_eq!(payment.memo, Some("shared request memo".to_string()));

    match &payment.ptype {
        WalletPaymentType::PaymentRequest {
            node_id,
            payment_request_id,
        } => {
            assert_eq!(node_id, &expected_node_id);
            assert_eq!(payment_request_id, &Some(shared_request_id));
        }
        other => panic!("unexpected payment type: {other:?}"),
    }
}

#[tokio::test]
async fn test_pay_shared_payment_request() {
    let mut ctx = wallet_ctx();

    let pid = Uuid::new_v4();
    let req_id = Uuid::new_v4();
    let tx_id = Uuid::new_v4();
    let receiver_node_id = node_id(NODE_ID_1);
    let expected_receiver_node_id = receiver_node_id.clone();
    let relays = vec![RelayUrl::from_str("wss://relay.example.com").unwrap()];

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.client
        .expect_mint_url()
        .times(2)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    ctx.nostr_transport
        .expect_relays()
        .return_const(vec![RelayUrl::from_str("wss://test.example.com").unwrap()]);

    ctx.contact_repo
        .expect_get_contacts_by_node_id()
        .times(1)
        .returning(|_| Ok(vec![]));

    let relays_clone = relays.clone();
    ctx.nostr_transport
        .expect_fetch_relay_list()
        .times(1)
        .returning(move |_, _| Ok(relays_clone.clone()));

    ctx.pocket
        .expect_send_proofs()
        .times(1)
        .returning(|_rid, _infos, _client, _swap| Ok(Default::default()));

    ctx.nostr_transport
        .expect_send_private_msg()
        .times(1)
        .returning(|_, _| Ok(EventId::from_byte_array([0u8; 32])));

    ctx.tx_repo.expect_store_tx().times(1).returning(move |tx| {
        assert_eq!(tx.direction, TransactionDirection::Outgoing);
        assert_eq!(tx.amount, Amount::ZERO);
        assert_eq!(tx.fees.swap, Amount::ZERO);
        assert_eq!(tx.fees.melt, Amount::ZERO);
        assert_eq!(tx.fees.network, Amount::ZERO);
        assert_eq!(tx.unit, CurrencyUnit::Sat);
        assert_eq!(tx.tstamp, 123);
        assert_eq!(tx.memo, Some("shared request memo".to_string()));
        assert_eq!(tx.payment_type, PaymentType::PaymentRequest);
        assert_eq!(tx.status, TransactionStatus::Pending);
        assert_eq!(tx.contact_node_id, Some(expected_receiver_node_id.clone()));
        assert_eq!(tx.payment_request_id, Some(req_id));
        assert_eq!(tx.nostr_event_id, Some(EventId::from_byte_array([0u8; 32])));
        Ok((tx_id, true))
    });

    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .times(1)
        .returning(|id, _| {
            Err(bcr_wallet_persistence::error::Error::PaymentRequestNotFound(id.to_string()))
        });

    let wlt = wallet(ctx).await;

    wlt.read().await.current_payments.insert(
        pid,
        PayReference {
            request_id: pid,
            unit: CurrencyUnit::Sat,
            fees: TransactionFees::default(),
            ptype: WalletPaymentType::PaymentRequest {
                node_id: receiver_node_id,
                payment_request_id: Some(req_id),
            },
            memo: Some("shared request memo".to_string()),
        },
    );
    let (res_tx_id, token) = wlt.read().await.pay(pid, 123).await.unwrap();

    assert_eq!(res_tx_id, tx_id);
    assert!(token.is_none());
}

#[tokio::test]
async fn test_pay_payment_request_marks_local_request_paid() {
    let mut ctx = wallet_ctx();

    let pid = Uuid::new_v4();
    let req_id = Uuid::new_v4();
    let tx_id = Uuid::new_v4();
    let receiver_node_id = node_id(NODE_ID_1);
    let expected_receiver_node_id = receiver_node_id.clone();
    let relays = vec![RelayUrl::from_str("wss://relay.example.com").unwrap()];

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.client
        .expect_mint_url()
        .times(2)
        .return_const(url::Url::from_str("https://mint.example").unwrap());

    ctx.nostr_transport
        .expect_relays()
        .return_const(vec![RelayUrl::from_str("wss://test.example.com").unwrap()]);

    ctx.contact_repo
        .expect_get_contacts_by_node_id()
        .times(1)
        .returning(|_| Ok(vec![]));

    let relays_clone = relays.clone();
    ctx.nostr_transport
        .expect_fetch_relay_list()
        .times(1)
        .returning(move |_, _| Ok(relays_clone.clone()));

    ctx.pocket
        .expect_send_proofs()
        .times(1)
        .returning(|_rid, _infos, _client, _swap| Ok(Default::default()));

    ctx.nostr_transport
        .expect_send_private_msg()
        .times(1)
        .returning(|_, _| Ok(EventId::from_byte_array([0u8; 32])));

    ctx.tx_repo.expect_store_tx().times(1).returning(move |tx| {
        assert_eq!(tx.direction, TransactionDirection::Outgoing);
        assert_eq!(tx.amount, Amount::ZERO);
        assert_eq!(tx.fees.swap, Amount::ZERO);
        assert_eq!(tx.fees.melt, Amount::ZERO);
        assert_eq!(tx.fees.network, Amount::ZERO);
        assert_eq!(tx.unit, CurrencyUnit::Sat);
        assert_eq!(tx.tstamp, 123);
        assert_eq!(tx.memo, Some("shared request memo".to_string()));
        assert_eq!(tx.payment_type, PaymentType::PaymentRequest);
        assert_eq!(tx.status, TransactionStatus::Pending);
        assert_eq!(tx.contact_node_id, Some(expected_receiver_node_id.clone()));
        assert_eq!(tx.payment_request_id, Some(req_id));
        assert_eq!(tx.nostr_event_id, Some(EventId::from_byte_array([0u8; 32])));
        Ok((tx_id, true))
    });

    ctx.payment_request_repo
        .expect_apply_payment_request_transition()
        .times(1)
        .returning(move |id, transition| {
            assert_eq!(id, req_id);
            assert_eq!(transition.target_state, PaymentRequestState::Paid { tx_id });
            Ok(PaymentRequestTransitionOutcome::Applied)
        });

    let wlt = wallet(ctx).await;

    wlt.read().await.current_payments.insert(
        pid,
        PayReference {
            request_id: pid,
            unit: CurrencyUnit::Sat,
            fees: TransactionFees::default(),
            ptype: WalletPaymentType::PaymentRequest {
                node_id: receiver_node_id,
                payment_request_id: Some(req_id),
            },
            memo: Some("shared request memo".to_string()),
        },
    );
    let (res_tx_id, token) = wlt.read().await.pay(pid, 123).await.unwrap();

    assert_eq!(res_tx_id, tx_id);
    assert!(token.is_none());
}

#[tokio::test]
async fn test_prepare_pay_to_node_id() {
    let mut ctx = wallet_ctx();
    let receiver = node_id(NODE_ID_1);

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));
    ctx.pocket
        .expect_prepare_send()
        .times(1)
        .returning(|amount, _infos| {
            assert_eq!(amount, Amount::from(21));
            Ok(Default::default())
        });

    let wlt = wallet(ctx).await;

    let summary = wlt
        .read()
        .await
        .prepare_pay_to_node_id(
            receiver.clone(),
            Amount::from(21),
            CurrencyUnit::Sat,
            Some("node memo".to_string()),
        )
        .await
        .unwrap();

    assert_eq!(summary.ptype, PaymentType::Contact);

    let wallet_guard = wlt.read().await;
    let payment = wallet_guard
        .current_payments
        .take(summary.request_id)
        .expect("payment reference is set");
    assert_eq!(payment.memo, Some("node memo".to_string()));
    match &payment.ptype {
        WalletPaymentType::PaymentRequest {
            node_id,
            payment_request_id,
        } => {
            assert_eq!(node_id, &receiver);
            assert!(payment_request_id.is_none());
        }
        other => panic!("unexpected payment type: {other:?}"),
    }
}

#[tokio::test]
async fn test_prepare_pay_to_node_id_wrong_network() {
    let ctx = wallet_ctx();
    let wlt = wallet(ctx).await;

    let res = wlt
        .read()
        .await
        .prepare_pay_to_node_id(
            NodeId::new(test_other_pub_key(), bitcoin::Network::Bitcoin),
            Amount::from(21),
            CurrencyUnit::Sat,
            None,
        )
        .await;

    assert!(matches!(res, Err(Error::InvalidNetwork(..))));
    assert_eq!(wlt.read().await.current_payments.len(), 0);
}

#[tokio::test]
async fn test_pay_to_node_id() {
    let mut ctx = wallet_ctx();
    let tx_id = Uuid::new_v4();
    let receiver = node_id(NODE_ID_1);
    let expected_receiver = receiver.clone();
    let expected_npub = receiver.npub();
    let known_relay = RelayUrl::from_str("wss://test.example.com").unwrap();

    ctx.client
        .expect_get_mint_keysets()
        .times(2)
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_mint_url()
        .times(2)
        .return_const(url::Url::from_str("https://mint.example").unwrap());
    ctx.pocket
        .expect_prepare_send()
        .times(1)
        .returning(|_amount, _infos| Ok(Default::default()));
    ctx.pocket
        .expect_send_proofs()
        .times(1)
        .returning(|_rid, _infos, _client, _swap| Ok(Default::default()));
    ctx.contact_repo
        .expect_get_contacts_by_node_id()
        .times(1)
        .returning(|_| Ok(vec![]));
    ctx.nostr_transport
        .expect_relays()
        .return_const(vec![known_relay.clone()]);
    ctx.nostr_transport
        .expect_fetch_relay_list()
        .times(1)
        .returning(|_, _| Err(TransportError::Network("offline".to_string())));
    ctx.nostr_transport
        .expect_send_private_msg()
        .times(1)
        .withf(move |recipient, _| {
            Nip19Profile::from_bech32(recipient).is_ok_and(|p| {
                p.public_key == expected_npub && p.relays == vec![known_relay.clone()]
            })
        })
        .returning(|_, _| Ok(EventId::from_byte_array([0u8; 32])));
    ctx.tx_repo.expect_store_tx().times(1).returning(move |tx| {
        assert_eq!(tx.direction, TransactionDirection::Outgoing);
        assert_eq!(tx.payment_type, PaymentType::Contact);
        assert_eq!(tx.status, TransactionStatus::Pending);
        assert_eq!(tx.contact_node_id, Some(expected_receiver.clone()));
        assert!(tx.payment_request_id.is_none());
        assert_eq!(tx.nostr_event_id, Some(EventId::from_byte_array([0u8; 32])));
        Ok((tx_id, true))
    });

    let wlt = wallet(ctx).await;

    let summary = wlt
        .read()
        .await
        .prepare_pay_to_node_id(receiver, Amount::from(21), CurrencyUnit::Sat, None)
        .await
        .unwrap();

    let (res_tx_id, token) = wlt.read().await.pay(summary.request_id, 123).await.unwrap();

    assert_eq!(res_tx_id, tx_id);
    assert!(token.is_none());
}

#[tokio::test]
async fn test_reclaim_foreign_mint_proofs_success() {
    let mut ctx = wallet_ctx();

    let mint_url = url::Url::from_str("https://mint.example").unwrap();
    let clowder_id = test_pub_key();
    let tx_id = Uuid::new_v4();

    let (info, _keyset, proofs) = test_keyset_and_proofs(&[Amount::from(8), Amount::from(16)]);

    let keyset_infos = HashMap::from([(info.id, info.clone())]);

    let expected_ys: Vec<cashu::PublicKey> = proofs
        .iter()
        .map(|proof| proof.y().expect("valid proof y"))
        .collect();

    let foreign_mint_proofs = vec![
        ForeignMintProof {
            clowder_id,
            proof: proofs[0].clone(),
            reason: ForeignMintProofReason::MintOffline,
        },
        ForeignMintProof {
            clowder_id,
            proof: proofs[1].clone(),
            reason: ForeignMintProofReason::WalletOffline,
        },
    ];

    ctx.client
        .expect_get_clowder_betas()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.client.expect_mint_url().return_const(mint_url.clone());

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(move || Ok(keyset_infos.values().cloned().collect()));

    let check_ys = expected_ys.clone();
    ctx.client
        .expect_post_check_state()
        .times(1)
        .withf(move |req| req.ys.iter().collect::<HashSet<_>>() == check_ys.iter().collect())
        .returning(|req| {
            Ok(req
                .ys
                .into_iter()
                .map(|y| cashu::ProofState {
                    y,
                    state: cashu::State::Unspent,
                    witness: None,
                })
                .collect())
        });

    ctx.pocket
        .expect_fetch_foreign_mint_proofs()
        .times(1)
        .return_once(move || Ok(foreign_mint_proofs));

    let received_ys = expected_ys.clone();

    ctx.pocket.expect_receive_proofs().times(1).return_once(
        move |_client, received_keysets, received_proofs, _swap_config| {
            assert!(received_keysets.contains_key(&info.id));
            assert_eq!(received_proofs.len(), 2);
            assert_eq!(received_proofs.total_amount().unwrap(), Amount::from(24),);

            Ok((Amount::from(24), received_ys, None))
        },
    );

    let deleted_ys = expected_ys.clone();
    ctx.pocket
        .expect_delete_foreign_mint_proofs()
        .times(1)
        .withf(move |actual_clowder_id, actual_ys| {
            *actual_clowder_id == clowder_id && *actual_ys == deleted_ys
        })
        .returning(|_, _| ());

    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .return_once(move |tx| {
            assert_eq!(tx.direction, TransactionDirection::Incoming,);
            assert_eq!(tx.amount, Amount::from(24));
            assert_eq!(tx.fees.swap, Amount::ZERO);
            assert_eq!(tx.unit, CurrencyUnit::Sat);
            assert_eq!(tx.payment_type, PaymentType::Token);
            assert_eq!(tx.status, TransactionStatus::Settled,);

            Ok((tx_id, true))
        });

    let wlt = wallet(ctx).await;
    let reclaimed = wlt
        .read()
        .await
        .reclaim_foreign_mint_proofs()
        .await
        .expect("reclaim_foreign_mint_proofs works");
    assert_eq!(
        reclaimed,
        BTreeMap::from([(CurrencyUnit::Sat, Amount::from(24))])
    );
}

#[tokio::test]
async fn reclaim_foreign_mint_proofs_drops_spent() {
    let mut ctx = wallet_ctx();

    let mint_url = url::Url::from_str("https://mint.example").unwrap();
    let clowder_id = test_pub_key();
    let tx_id = Uuid::new_v4();

    let (info, _keyset, proofs) =
        test_keyset_and_proofs(&[Amount::from(8), Amount::from(16), Amount::from(4)]);
    let keyset_infos = HashMap::from([(info.id, info.clone())]);

    let spent_y = proofs[0].y().expect("valid proof y");
    let unspent_ys: Vec<cashu::PublicKey> = vec![
        proofs[1].y().expect("valid proof y"),
        proofs[2].y().expect("valid proof y"),
    ];

    let foreign_mint_proofs = vec![
        ForeignMintProof {
            clowder_id,
            proof: proofs[0].clone(),
            reason: ForeignMintProofReason::MintOffline,
        },
        ForeignMintProof {
            clowder_id,
            proof: proofs[1].clone(),
            reason: ForeignMintProofReason::MintOffline,
        },
        ForeignMintProof {
            clowder_id,
            proof: proofs[2].clone(),
            reason: ForeignMintProofReason::WalletOffline,
        },
    ];

    ctx.client
        .expect_get_clowder_betas()
        .times(1)
        .returning(|| Ok(vec![]));

    ctx.client.expect_mint_url().return_const(mint_url.clone());

    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(move || Ok(keyset_infos.values().cloned().collect()));

    ctx.client
        .expect_post_check_state()
        .times(1)
        .returning(move |req| {
            Ok(req
                .ys
                .into_iter()
                .map(|y| cashu::ProofState {
                    y,
                    state: if y == spent_y {
                        cashu::State::Spent
                    } else {
                        cashu::State::Unspent
                    },
                    witness: None,
                })
                .collect())
        });

    ctx.pocket
        .expect_fetch_foreign_mint_proofs()
        .times(1)
        .return_once(move || Ok(foreign_mint_proofs));

    let received_ys = unspent_ys.clone();
    ctx.pocket.expect_receive_proofs().times(1).return_once(
        move |_client, received_keysets, received_proofs, _swap_config| {
            assert!(received_keysets.contains_key(&info.id));
            assert_eq!(received_proofs.len(), 2);
            assert_eq!(received_proofs.total_amount().unwrap(), Amount::from(20));

            Ok((Amount::from(20), received_ys, None))
        },
    );

    ctx.pocket
        .expect_delete_foreign_mint_proofs()
        .times(1)
        .withf(move |actual_clowder_id, actual_ys| {
            *actual_clowder_id == clowder_id && *actual_ys == vec![spent_y]
        })
        .returning(|_, _| ());

    let deleted_unspent_ys = unspent_ys.clone();
    ctx.pocket
        .expect_delete_foreign_mint_proofs()
        .times(1)
        .withf(move |actual_clowder_id, actual_ys| {
            *actual_clowder_id == clowder_id && *actual_ys == deleted_unspent_ys
        })
        .returning(|_, _| ());

    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .return_once(move |tx| {
            assert_eq!(tx.direction, TransactionDirection::Incoming);
            assert_eq!(tx.amount, Amount::from(20));
            assert_eq!(tx.status, TransactionStatus::Settled);
            Ok((tx_id, true))
        });

    let wlt = wallet(ctx).await;
    let reclaimed = wlt
        .read()
        .await
        .reclaim_foreign_mint_proofs()
        .await
        .expect("reclaim_foreign_mint_proofs works");
    assert_eq!(reclaimed[&CurrencyUnit::Sat], Amount::from(20));
}

async fn reclaim_rejecting(rejected: &'static [u64]) -> (Amount, Vec<Vec<cashu::PublicKey>>) {
    let mut ctx = wallet_ctx();
    let mint_url = url::Url::from_str("https://mint.example").unwrap();
    let clowder_id = test_pub_key();
    let (info, _keyset, proofs) = test_keyset_and_proofs(&[Amount::from(8), Amount::from(16)]);
    let keyset_infos = HashMap::from([(info.id, info.clone())]);
    let foreign_mint_proofs = proofs
        .into_iter()
        .map(|proof| ForeignMintProof {
            clowder_id,
            proof,
            reason: ForeignMintProofReason::MintOffline,
        })
        .collect();

    ctx.client
        .expect_get_clowder_betas()
        .returning(|| Ok(vec![]));
    ctx.client.expect_mint_url().return_const(mint_url);
    ctx.client
        .expect_get_mint_keysets()
        .returning(move || Ok(keyset_infos.values().cloned().collect()));
    ctx.client.expect_post_check_state().returning(|req| {
        Ok(req
            .ys
            .into_iter()
            .map(|y| cashu::ProofState {
                y,
                state: cashu::State::Unspent,
                witness: None,
            })
            .collect())
    });
    ctx.pocket
        .expect_fetch_foreign_mint_proofs()
        .return_once(move || Ok(foreign_mint_proofs));
    ctx.pocket
        .expect_receive_proofs()
        .returning(move |_client, _keysets, proofs, _swap_config| {
            if proofs.len() > 1 || rejected.contains(&proofs[0].amount.to_u64()) {
                return Err(Error::Mint(
                    bcr_common::client::mint::Error::InvalidRequest(
                        bcr_common::client::mint::BRError::Generic("proof rejected".into()),
                    ),
                ));
            }
            Ok((proofs[0].amount, vec![proofs[0].y().unwrap()], None))
        });
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = deleted.clone();
    ctx.pocket
        .expect_delete_foreign_mint_proofs()
        .returning(move |_, ys| recorded.lock().unwrap().push(ys));
    ctx.tx_repo
        .expect_store_tx()
        .returning(|_| Ok((Uuid::new_v4(), true)));

    let wlt = wallet(ctx).await;
    let reclaimed = wlt
        .read()
        .await
        .reclaim_foreign_mint_proofs()
        .await
        .expect("reclaim_foreign_mint_proofs works");
    let deleted = deleted.lock().unwrap().clone();
    (reclaimed[&CurrencyUnit::Sat], deleted)
}

#[tokio::test]
async fn reclaim_foreign_mint_proofs_drops_a_proof_the_mint_rejects() {
    let (reclaimed, deleted) = reclaim_rejecting(&[16]).await;
    assert_eq!(reclaimed, Amount::from(8));
    assert_eq!(deleted.len(), 2, "the reclaimed and the rejected proof");
}

#[tokio::test]
async fn reclaim_foreign_mint_proofs_keeps_proofs_when_the_mint_rejects_all() {
    let (reclaimed, deleted) = reclaim_rejecting(&[8, 16]).await;
    assert_eq!(reclaimed, Amount::ZERO);
    assert!(
        deleted.is_empty(),
        "a mint rejecting everything proves no proof broken"
    );
}

#[tokio::test]
async fn offline_token_payment_stays_in_the_pocket_of_its_unit() {
    for unit in [CurrencyUnit::Sat, CurrencyUnit::Eur] {
        assert_offline_token_payment(unit).await;
    }
}

async fn assert_offline_token_payment(unit: CurrencyUnit) {
    let mut ctx = wallet_ctx();

    let request_id = Uuid::new_v4();
    let tx_id = Uuid::new_v4();
    let now = 123;
    let send_amount = Amount::from(16u64);
    let fees = TransactionFees {
        swap: Amount::from(1u64),
        ..Default::default()
    };
    let memo = Some("offline token payment".to_string());
    let wallet_mint_url = url::Url::from_str("https://wallet-mint.example").unwrap();
    let substitute_url = url::Url::from_str("https://substitute.example").unwrap();
    let substitute_beta_url = url::Url::from_str("https://substitute-beta.example").unwrap();

    let substitute_keypair = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
    let substitute_clowder_id = secp256k1::PublicKey::from_keypair(&substitute_keypair);

    // 24 total, 16 payment, 8 change
    let amounts = [Amount::from(8u64), Amount::from(16u64)];
    let (_, local_keyset) = test_keyset(unit.clone(), [1; 32], None);
    let mut local_proofs = core_tests::generate_random_ecash_proofs(&local_keyset, &amounts);

    add_test_dleqs(&mut local_proofs);
    let local_proofs_by_y: HashMap<_, _> = local_proofs
        .iter()
        .cloned()
        .map(|proof| (proof.y().unwrap(), proof))
        .collect();

    let (substitute_info, substitute_mint_keyset) = test_keyset(unit.clone(), [2; 32], None);
    let mut substitute_proofs =
        core_tests::generate_random_ecash_proofs(&substitute_mint_keyset, &amounts);
    let substitute_kid = substitute_info.id;
    add_test_dleqs(&mut substitute_proofs);
    let unlocked_payment_proofs =
        core_tests::generate_random_ecash_proofs(&substitute_mint_keyset, &[send_amount]);
    assert!(
        unlocked_payment_proofs
            .iter()
            .all(|proof| { proof.witness.is_none() && proof.p2pk_e.is_none() })
    );

    let expected_payment_ys: Vec<_> = unlocked_payment_proofs
        .iter()
        .map(|proof| proof.y().unwrap())
        .collect();

    ctx.client
        .expect_mint_url()
        .return_const(wallet_mint_url.clone());

    ctx.pocket
        .expect_exchange_key()
        .returning(|proofs| crate::pocket::exchange_key(&zero_seed(), proofs));

    let local_proofs_for_mock = local_proofs_by_y.clone();

    ctx.pocket
        .expect_return_proofs_to_send_for_offline_payment()
        .times(1)
        .return_once(move |actual_request_id| {
            assert_eq!(actual_request_id, request_id);

            Ok((send_amount, local_proofs_for_mock, Default::default()))
        });

    let unlocked_payment_proofs_for_mock = unlocked_payment_proofs.clone();
    ctx.pocket
        .expect_swap_to_unlocked_substitute_proofs()
        .times(1)
        .return_once(
            move |received_substitute_proofs,
                  received_keyset_infos,
                  received_keysets,
                  _substitute_client,
                  received_clowder_id,
                  _beta_provider,
                  received_send_amount,
                  received_swap_config| {
                assert_eq!(
                    received_substitute_proofs.total_amount().unwrap(),
                    Amount::from(24u64)
                );
                assert!(
                    received_substitute_proofs
                        .iter()
                        .all(|proof| proof.witness.is_some())
                );
                assert_eq!(received_clowder_id, substitute_clowder_id);
                assert_eq!(received_send_amount, send_amount);
                assert_eq!(received_swap_config.alpha_pk, substitute_clowder_id);
                assert_eq!(received_swap_config.expiry, time::Duration::seconds(60));
                assert!(received_keyset_infos.contains_key(&substitute_kid));
                assert!(received_keysets.contains_key(&substitute_kid));
                Ok(unlocked_payment_proofs_for_mock)
            },
        );

    let expected_ys_for_tx = expected_payment_ys.clone();
    let expected_memo_for_tx = memo.clone();
    let expected_unit_for_tx = unit.clone();
    let expected_substitute_url_for_tx = substitute_url.clone();

    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .return_once(move |tx| {
            assert_eq!(tx.mint_url, to_mint_url(&expected_substitute_url_for_tx));
            assert_eq!(tx.direction, TransactionDirection::Outgoing);
            assert_eq!(tx.amount, send_amount);
            assert_eq!(tx.fees.swap, Amount::from(1u64));
            assert_eq!(tx.fees.melt, Amount::ZERO);
            assert_eq!(tx.fees.network, Amount::ZERO);
            assert_eq!(tx.unit, expected_unit_for_tx);
            assert_eq!(tx.tstamp, now);
            assert_eq!(tx.memo, expected_memo_for_tx);
            assert_eq!(tx.payment_type, PaymentType::Token);
            assert_eq!(tx.status, TransactionStatus::Pending);
            assert_eq!(tx.ys, expected_ys_for_tx);
            assert!(tx.quote_id.is_none());
            assert!(tx.payment_request_id.is_none());
            assert!(tx.nostr_event_id.is_none());
            assert!(tx.btc_tx_id.is_none());
            assert!(tx.contact_node_id.is_none());

            Ok((tx_id, true))
        });

    let mut substitute_client = MockClowderMintConnector::new();
    let voted_substitute_url = substitute_url.clone();
    substitute_client
        .expect_get_alpha_substitute()
        .times(1)
        .return_once(move |_wallet_clowder_id| {
            Ok(wire_clowder::ConnectedMintResponse {
                mint: voted_substitute_url,
                clowder: url::Url::from_str("https://substitute-clowder.example").unwrap(),
                node_id: substitute_clowder_id,
            })
        });
    substitute_client
        .expect_get_clowder_id()
        .times(1)
        .returning(move || Ok(substitute_clowder_id));
    substitute_client
        .expect_get_alpha_offline()
        .times(1)
        .returning(|_| {
            Ok(wire_clowder::OfflineResponse {
                offline: true,
                evidence_digest: Some([7u8; 32]),
            })
        });

    let beta_url_for_response = substitute_beta_url.clone();
    substitute_client
        .expect_get_clowder_betas()
        .times(1)
        .return_once(move || {
            Ok(vec![ClowderBeta {
                url: beta_url_for_response,
                clowder_id: test_pub_key(),
            }])
        });
    let exchanged_proofs_for_mock = substitute_proofs.clone();
    substitute_client
        .expect_post_offline_exchange()
        .times(1)
        .return_once(
            move |fingerprints,
                  hash_locks,
                  wallet_public_key,
                  _wallet_signature,
                  received_substitute_clowder_id| {
                assert_eq!(fingerprints.len(), 2);
                assert_eq!(hash_locks.len(), 2);
                assert_eq!(received_substitute_clowder_id, substitute_clowder_id);

                Ok(exchange_locked(
                    exchanged_proofs_for_mock,
                    &hash_locks,
                    wallet_public_key,
                    received_substitute_clowder_id,
                ))
            },
        );
    let substitute_info_for_mock = substitute_info.clone();
    substitute_client
        .expect_get_mint_keysets()
        .times(1)
        .return_once(move || Ok(vec![substitute_info_for_mock]));

    let substitute_keyset_for_mock = substitute_mint_keyset.clone();
    substitute_client
        .expect_get_mint_keyset()
        .times(1)
        .return_once(move |received_kid| {
            assert_eq!(received_kid, substitute_kid);

            Ok(bcr_wallet_core::util::to_keyset(
                &substitute_keyset_for_mock,
                None,
            ))
        });

    let substitute_client: Arc<dyn ClowderMintConnector> = Arc::new(substitute_client);
    let substitute_beta: Arc<dyn ClowderMintConnector> = Arc::new(MockClowderMintConnector::new());

    let paying = std::mem::replace(&mut ctx.pocket, MockUnitPocket::new());
    let mut wlt = wallet(ctx).await;
    // any other pocket has no expectations: reaching it panics
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (
                CurrencyUnit::Sat,
                maintenance_test_slot(MockUnitPocket::new()),
            ),
            (unit.clone(), maintenance_test_slot(paying)),
        ]),
    );
    wlt = wallet_with_betas(
        wlt,
        vec![(
            WalletBeta {
                url: substitute_url.clone(),
                clowder_id: Some(substitute_clowder_id),
            },
            substitute_client,
        )],
    )
    .await;
    let expected_factory_url = substitute_beta_url.clone();
    wlt.write().await.client_factory = Arc::new(move |actual_url| {
        assert_eq!(actual_url, expected_factory_url);
        substitute_beta.clone()
    });

    let (result_tx_id, token) = wlt
        .read()
        .await
        .offline_pay_by_token(request_id, unit.clone(), fees, memo.clone(), now)
        .await
        .expect("offline token payment works");
    assert_eq!(result_tx_id, tx_id);
    let token = token.expect("offline token payment returns a token");
    assert_eq!(from_mint_url(&token.mint_url().unwrap()), substitute_url);
    assert_eq!(token.unit(), Some(unit));
    assert_eq!(token.memo().as_deref(), memo.as_deref());
    let token_proofs = token
        .proofs(&[substitute_info])
        .expect("returned token contains valid substitute proofs");
    assert_eq!(token_proofs.total_amount().unwrap(), send_amount.to_u64());
    assert_eq!(token_proofs.len(), 1);
}

struct ExchangeLockFixture {
    pdb: Arc<bcr_wallet_persistence::redb::pocket::PocketDB>,
    alpha_client: MockClowderMintConnector,
    alpha_proofs: Vec<cashu::Proof>,
    alpha_url: url::Url,
    path: Vec<wire_clowder::ConnectedMintResponse>,
    keyset: ecash::MintKeySet,
}

fn exchange_lock_fixture(alpha_signs: bool) -> ExchangeLockFixture {
    let pdb = Arc::new(
        bcr_wallet_persistence::test_utils::tests::in_memory_pocket_db("w-1", CurrencyUnit::Sat),
    );

    let alpha_url = url::Url::from_str("https://alpha.test").unwrap();
    let alpha_beta_url = url::Url::from_str("https://alpha-beta.test").unwrap();
    let (info, keyset) = core_tests::generate_random_ecash_keyset();
    let kid = info.id;
    let k_infos = test_kinfos(info);
    let alpha_proofs =
        core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8), Amount::from(2)]);

    let mut alpha_client = MockClowderMintConnector::new();
    alpha_client.expect_get_clowder_betas().returning(move || {
        Ok(vec![ClowderBeta {
            url: alpha_beta_url.clone(),
            clowder_id: test_pub_key(),
        }])
    });
    alpha_client
        .expect_get_mint_keysets()
        .returning(move || Ok(k_infos.values().cloned().collect()));
    let keyset_for_lookup = keyset.clone();
    alpha_client
        .expect_get_mint_keyset()
        .with(mockall::predicate::eq(kid))
        .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&keyset_for_lookup, None)));
    let keyset_for_signing = keyset.clone();

    alpha_client
        .expect_post_swap_commitment()
        .times(1)
        .returning(|inputs, outputs, _, _, _| {
            Ok(crate::external::mint::SwapCommitmentResult {
                inputs_ys: inputs.iter().map(|p| p.y().unwrap()).collect(),
                outputs,
                ..mock_commitment_result()
            })
        });
    alpha_client
        .expect_post_swap_committed()
        .times(1)
        .returning(move |_, outputs, _| {
            if !alpha_signs {
                return Err(Error::Swap("connection reset".into()));
            }
            let amounts = outputs.iter().map(|b| b.amount).collect::<Vec<_>>();
            Ok(core_tests::generate_ecash_signatures(
                &keyset_for_signing,
                &amounts,
            ))
        });

    let hop = |mint: &str, node_id| wire_clowder::ConnectedMintResponse {
        mint: url::Url::from_str(mint).unwrap(),
        clowder: url::Url::from_str("https://clowder.test").unwrap(),
        node_id,
    };
    let path = vec![
        hop("https://alpha.test", test_other_pub_key()),
        hop("https://middle.test", test_pub_key()),
        hop("https://wallet-mint.test", test_pub_key()),
    ];

    ExchangeLockFixture {
        pdb,
        alpha_client,
        alpha_proofs,
        alpha_url,
        path,
        keyset,
    }
}

async fn exchange_lock_wallet(
    mut ctx: MockWalletCtx,
    pdb: Arc<bcr_wallet_persistence::redb::pocket::PocketDB>,
) -> Arc<RwLock<Wallet>> {
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://wallet-mint.test").unwrap());
    let pocket = crate::pocket::unit::Pocket::new(
        CurrencyUnit::Sat,
        pdb,
        Arc::new(bcr_wallet_persistence::MockMintMeltRepository::new()),
        bip39::Mnemonic::generate(bip39::WordCount::Words12)
            .unwrap()
            .to_seed(""),
        Arc::new(crate::pocket::test_utils::tests::test_beta_provider()),
    );
    let wlt = wallet_with_pocket(ctx, Box::new(pocket)).await;
    let mut alpha_beta = MockClowderMintConnector::new();
    setup_attestation_mock(&mut alpha_beta);
    let alpha_beta: Arc<dyn ClowderMintConnector> = Arc::new(alpha_beta);
    wlt.write().await.client_factory = Arc::new(move |_| alpha_beta.clone());
    wlt
}

fn secrets(proofs: &[cashu::Proof]) -> Vec<cashu::secret::Secret> {
    proofs.iter().map(|p| p.secret.clone()).collect()
}

#[tokio::test]
async fn exchange_record_before_lock_holds_locked_proofs_when_exchange_fails() {
    let fx = exchange_lock_fixture(true);
    let mut ctx = wallet_ctx();
    ctx.client
        .expect_post_online_exchange()
        .times(crate::config::MAX_INTERMINT_ATTEMPTS as usize)
        .returning(|_, _| {
            Err(bcr_common::client::mint::Error::Internal(
                "beta unreachable".to_string(),
            ))
        });
    let wlt = exchange_lock_wallet(ctx, fx.pdb.clone()).await;

    let tstamp = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
    let guard = wlt.read().await;
    let res = guard
        .online_exchange(
            &guard.pockets.default_slot(),
            fx.alpha_proofs.clone(),
            fx.alpha_url.clone(),
            Arc::new(fx.alpha_client),
            fx.path.clone(),
            tstamp,
        )
        .await;
    assert!(matches!(res, Err(Error::MaxExchangeAttempts)));

    let records = fx.pdb.list_exchange_records().await.unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    let locked = record.locked_proofs.as_ref().expect("locked proofs stored");
    assert_eq!(locked.total_amount().unwrap(), Amount::from(10));
    for proof in locked {
        assert_eq!(htlc::htlc_lock(proof).unwrap().0, record.hash_lock);
    }
    assert!(fx.pdb.list_commitments().await.unwrap().is_empty());
}

struct UnansweredLockSwap {
    fx: ExchangeLockFixture,
    wlt: Arc<RwLock<Wallet>>,
    record: bcr_wallet_persistence::ExchangeRecord,
    commitment: bcr_wallet_persistence::SwapCommitmentRecord,
}

async fn unanswered_lock_swap() -> UnansweredLockSwap {
    let mut fx = exchange_lock_fixture(false);
    let wlt = exchange_lock_wallet(wallet_ctx(), fx.pdb.clone()).await;
    let alpha_client = std::mem::replace(&mut fx.alpha_client, MockClowderMintConnector::new());
    let tstamp = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
    let guard = wlt.read().await;
    let res = guard
        .online_exchange(
            &guard.pockets.default_slot(),
            fx.alpha_proofs.clone(),
            fx.alpha_url.clone(),
            Arc::new(alpha_client),
            fx.path.clone(),
            tstamp,
        )
        .await;
    drop(guard);
    assert!(res.is_err());
    let mut records = fx.pdb.list_exchange_records().await.unwrap();
    assert_eq!(records.len(), 1);
    let record = records.pop().unwrap();
    assert!(record.locked_proofs.is_none());
    assert_eq!(secrets(&record.alpha_inputs), secrets(&fx.alpha_proofs));
    let mut commitments = fx.pdb.list_commitments().await.unwrap();
    assert_eq!(commitments.len(), 1);
    let commitment = commitments.pop().unwrap();
    UnansweredLockSwap {
        fx,
        wlt,
        record,
        commitment,
    }
}

fn sign_blinds(
    keyset: &bcr_common::ecash::MintKeySet,
    blinds: &[cashu::BlindedMessage],
) -> Vec<cashu::BlindSignature> {
    let amounts: Vec<Amount> = blinds.iter().map(|b| b.amount).collect();
    core_tests::generate_ecash_signatures(keyset, &amounts)
}

fn recovery_alpha(
    s: &UnansweredLockSwap,
    restored: bool,
    spend_state: Option<cashu::State>,
) -> MockClowderMintConnector {
    let mut alpha = MockClowderMintConnector::new();
    let blinds = s.record.blinded_messages();
    let signatures = sign_blinds(&s.fx.keyset, &blinds);
    let expected = blinds.clone();
    alpha
        .expect_post_restore()
        .times(1)
        .withf(move |req| req.outputs == expected)
        .returning(move |_| {
            Ok(if restored {
                blinds.iter().cloned().zip(signatures.clone()).collect()
            } else {
                vec![]
            })
        });
    match spend_state {
        None => {
            alpha.expect_post_check_state().times(0);
        }
        Some(state) => {
            let ys = s.commitment.inputs.clone();
            alpha
                .expect_post_check_state()
                .times(1)
                .withf(move |req| req.ys == ys)
                .returning(move |req| {
                    Ok(req
                        .ys
                        .iter()
                        .map(|y| cashu::ProofState {
                            y: *y,
                            state,
                            witness: None,
                        })
                        .collect())
                });
        }
    }
    alpha.expect_get_clowder_betas().returning(|| {
        Ok(vec![ClowderBeta {
            url: url::Url::from_str("https://alpha-beta.test").unwrap(),
            clowder_id: test_pub_key(),
        }])
    });
    let keyset = s.fx.keyset.clone();
    alpha
        .expect_get_mint_keyset()
        .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&keyset, None)));
    alpha
}

fn recovery_beta(
    s: &UnansweredLockSwap,
    protest: Option<wire_common::ProtestStatus>,
) -> MockClowderMintConnector {
    let mut beta = MockClowderMintConnector::new();
    let Some(status) = protest else {
        beta.expect_post_protest_swap().times(0);
        return beta;
    };
    let signatures = sign_blinds(&s.fx.keyset, &s.record.blinded_messages());
    let alpha_id = s.record.alpha_clowder_id;
    let input_secrets = secrets(&s.record.alpha_inputs);
    let commitment = s.commitment.clone();
    beta.expect_post_protest_swap()
        .times(1)
        .withf(move |req| {
            let content = STANDARD.decode(&commitment.body_content).unwrap();
            let msg = secp256k1::Message::from_digest(Sha256::hash(&content).to_byte_array());
            let ephemeral = secp256k1::Keypair::from_secret_key(
                secp256k1::SECP256K1,
                &commitment.ephemeral_secret,
            );
            req.alpha_id == alpha_id
                && req
                    .proofs
                    .iter()
                    .map(|p| p.secret.clone())
                    .collect::<Vec<_>>()
                    == input_secrets
                && req.proofs.iter().all(|p| p.dleq.is_none())
                && req.commitment == commitment.commitment
                && req.content == commitment.body_content
                && secp256k1::SECP256K1
                    .verify_schnorr(
                        &req.wallet_signature,
                        &msg,
                        &ephemeral.x_only_public_key().0,
                    )
                    .is_ok()
        })
        .returning(move |_| {
            ProtestOutcome::from_parts(
                status,
                matches!(status, wire_common::ProtestStatus::Resolved)
                    .then(|| signatures.iter().cloned().map(Into::into).collect()),
            )
            .map_err(|e| Error::MintClientInternal(e.to_string()))
        });
    beta
}

async fn connect_recovery(
    s: &UnansweredLockSwap,
    alpha: MockClowderMintConnector,
    beta: MockClowderMintConnector,
) {
    let alpha: Arc<dyn ClowderMintConnector> = Arc::new(alpha);
    let beta: Arc<dyn ClowderMintConnector> = Arc::new(beta);
    let alpha_url = s.fx.alpha_url.clone();
    s.wlt.write().await.client_factory = Arc::new(move |url| {
        if url == alpha_url {
            alpha.clone()
        } else {
            assert_eq!(url, url::Url::from_str("https://alpha-beta.test").unwrap());
            beta.clone()
        }
    });
}

async fn refund_after_locktime(s: &UnansweredLockSwap) -> usize {
    s.wlt
        .read()
        .await
        .refund_expired_exchanges(s.record.locktime + 1)
        .await
        .unwrap()
}

/// Asserts `s` was refunded as foreign mint proofs of its alpha, returning them
async fn assert_refunded(s: &UnansweredLockSwap, refunded: usize) -> Vec<cashu::Proof> {
    assert_eq!(refunded, 1);
    assert!(s.fx.pdb.list_exchange_records().await.unwrap().is_empty());
    assert!(s.fx.pdb.list_commitments().await.unwrap().is_empty());
    let stored = s.fx.pdb.load_foreign_mint_proofs().await.unwrap();
    for fmp in stored.iter() {
        assert_eq!(fmp.clowder_id, s.record.alpha_clowder_id);
        assert_eq!(
            fmp.reason,
            ForeignMintProofReason::ExchangeRefund {
                alpha_url: s.record.alpha_url.clone()
            }
        );
    }
    stored.into_iter().map(|fmp| fmp.proof).collect()
}

fn assert_locked_refund(s: &UnansweredLockSwap, proofs: &[cashu::Proof]) {
    let mut amounts: Vec<Amount> = proofs.iter().map(|p| p.amount).collect();
    amounts.sort();
    assert_eq!(amounts, vec![Amount::from(2), Amount::from(8)]);
    for proof in proofs {
        assert_eq!(htlc::htlc_lock(proof).unwrap().0, s.record.hash_lock);
        assert!(proof.witness.is_some());
    }
}

fn assert_alpha_inputs_refund(s: &UnansweredLockSwap, proofs: &[cashu::Proof]) {
    let mut refunded = secrets(proofs);
    let mut inputs = secrets(&s.record.alpha_inputs);
    refunded.sort_by_key(|secret| secret.to_string());
    inputs.sort_by_key(|secret| secret.to_string());
    assert_eq!(refunded, inputs);
}

#[tokio::test]
async fn exchange_lock_unanswered_dropped_response_is_protested_and_refunded() {
    let s = unanswered_lock_swap().await;
    let alpha = recovery_alpha(&s, false, Some(cashu::State::Spent));
    let beta = recovery_beta(&s, Some(wire_common::ProtestStatus::Resolved));
    connect_recovery(&s, alpha, beta).await;

    let refunded = refund_after_locktime(&s).await;
    assert_locked_refund(&s, &assert_refunded(&s, refunded).await);
}

#[tokio::test]
async fn exchange_lock_unanswered_restored_from_alpha_is_refunded() {
    let s = unanswered_lock_swap().await;
    let alpha = recovery_alpha(&s, true, None);
    let beta = recovery_beta(&s, None);
    connect_recovery(&s, alpha, beta).await;

    let refunded = refund_after_locktime(&s).await;
    assert_locked_refund(&s, &assert_refunded(&s, refunded).await);
}

#[tokio::test]
async fn exchange_lock_unanswered_never_executed_refunds_alpha_inputs() {
    let s = unanswered_lock_swap().await;
    let alpha = recovery_alpha(&s, false, Some(cashu::State::Unspent));
    let beta = recovery_beta(&s, None);
    connect_recovery(&s, alpha, beta).await;

    let refunded = refund_after_locktime(&s).await;
    assert_alpha_inputs_refund(&s, &assert_refunded(&s, refunded).await);
}

async fn assert_unanswered_lock_swap_kept(s: &UnansweredLockSwap, refunded: usize) {
    assert_eq!(refunded, 0);
    let records = s.fx.pdb.list_exchange_records().await.unwrap();
    assert_eq!(records.len(), 1);
    assert!(records[0].locked_proofs.is_none());
    let commitments = s.fx.pdb.list_commitments().await.unwrap();
    assert_eq!(commitments.len(), 1);
    assert_eq!(commitments[0].commitment, s.commitment.commitment);
    assert!(
        s.fx.pdb
            .load_foreign_mint_proofs()
            .await
            .unwrap()
            .is_empty()
    );
}

type SentExchange = (
    Vec<bcr_common::wire::keys::ProofFingerprint>,
    Vec<Sha256>,
    secp256k1::PublicKey,
    secp256k1::schnorr::Signature,
);

/// The EUR pocket a `MigrationCtx` wallet holds beside its SAT one
struct EurPocket {
    pdb: Arc<bcr_wallet_persistence::redb::pocket::PocketDB>,
    y: cashu::PublicKey,
    received: Arc<std::sync::Mutex<Vec<cashu::Proof>>>,
    swap_failures: usize,
}

impl EurPocket {
    fn received(&self) -> Amount {
        self.received.lock().unwrap().total_amount().unwrap()
    }

    async fn state(&self) -> MigrationJournalState {
        self.pdb
            .load()
            .await
            .unwrap()
            .remove(&self.y)
            .unwrap()
            .state
    }

    async fn slot(&self) -> PocketSlot {
        let mut pocket = migration_pocket(
            self.received.clone(),
            Arc::new(std::sync::Mutex::new(self.swap_failures)),
            Arc::new(std::sync::Mutex::new(Vec::new())),
            false,
        );
        let pocket_ys = self.pdb.list_all().await.unwrap();
        pocket
            .expect_retain_migratable_proofs()
            .return_once(move |_| Ok(pocket_ys));
        PocketSlot {
            pocket: Box::new(pocket),
            journal: self.pdb.clone(),
        }
    }
}

struct MigrationCtx {
    pdb: Arc<bcr_wallet_persistence::redb::pocket::PocketDB>,
    substitute_url: url::Url,
    alpha_proofs: Vec<cashu::Proof>,
    beta_proofs: HashMap<Sha256, cashu::Proof>,
    beta_infos: Vec<ecash::KeySetInfo>,
    eur: Option<EurPocket>,
    sent: Arc<std::sync::Mutex<Vec<SentExchange>>>,
    received: Arc<std::sync::Mutex<Vec<cashu::Proof>>>,
    lost: Arc<std::sync::Mutex<HashMap<cashu::PublicKey, bcr_common::client::mint::Error>>>,
    lock_secs: u64,
    lazy_units: Vec<CurrencyUnit>,
    unanswered: Vec<cashu::PublicKey>,
}

impl MigrationCtx {
    async fn new(unspent: &[u64], held: &[u64]) -> Self {
        let pdb = Arc::new(
            bcr_wallet_persistence::test_utils::tests::in_memory_pocket_db(
                "w-1",
                CurrencyUnit::Sat,
            ),
        );
        Self::seeded(pdb, unspent, held).await
    }

    async fn seeded(
        pdb: Arc<bcr_wallet_persistence::redb::pocket::PocketDB>,
        unspent: &[u64],
        held: &[u64],
    ) -> Self {
        let (_, alpha_keyset) = core_tests::generate_random_ecash_keyset();
        let amounts: Vec<_> = unspent
            .iter()
            .chain(held)
            .map(|a| Amount::from(*a))
            .collect();
        let mut alpha_proofs = core_tests::generate_random_ecash_proofs(&alpha_keyset, &amounts);
        add_test_dleqs(&mut alpha_proofs);
        let (beta_info, beta_keyset) = core_tests::generate_random_ecash_keyset();
        let mut beta_proofs = HashMap::new();
        for (i, alpha) in alpha_proofs.iter().enumerate() {
            if i < unspent.len() {
                pdb.store_new(alpha.clone()).await.unwrap();
            } else {
                pdb.store_pendingspent(alpha.clone()).await.unwrap();
            }
            let beta =
                core_tests::generate_random_ecash_proofs(&beta_keyset, &[alpha.amount]).remove(0);
            beta_proofs.insert(Sha256::hash(&alpha.secret.to_bytes()), beta);
        }
        Self {
            pdb,
            substitute_url: url::Url::from_str("https://substitute.example").unwrap(),
            alpha_proofs,
            beta_proofs,
            beta_infos: vec![beta_info.into()],
            eur: None,
            sent: Arc::new(std::sync::Mutex::new(Vec::new())),
            received: Arc::new(std::sync::Mutex::new(Vec::new())),
            lost: Arc::new(std::sync::Mutex::new(HashMap::new())),
            lock_secs: 3600,
            lazy_units: vec![],
            unanswered: vec![],
        }
    }

    /// A wallet with 8 SAT and 16 EUR, returned with the substitute's EUR keyset
    async fn sat_and_eur() -> (Self, ecash::KeySetInfo) {
        let mut t = Self::new(&[8], &[]).await;
        let (_, alpha_keyset) = test_keyset(CurrencyUnit::Eur, [1; 32], None);
        let (beta_info, beta_keyset) = test_keyset(CurrencyUnit::Eur, [2; 32], None);
        let amount = [Amount::from(16)];
        let mut alpha = core_tests::generate_random_ecash_proofs(&alpha_keyset, &amount);
        add_test_dleqs(&mut alpha);
        let alpha = alpha.remove(0);
        let beta = core_tests::generate_random_ecash_proofs(&beta_keyset, &amount).remove(0);
        t.beta_proofs
            .insert(Sha256::hash(&alpha.secret.to_bytes()), beta);
        let pdb = Arc::new(
            bcr_wallet_persistence::test_utils::tests::in_memory_pocket_db(
                "w-1",
                CurrencyUnit::Eur,
            ),
        );
        pdb.store_new(alpha.clone()).await.unwrap();
        t.eur = Some(EurPocket {
            pdb,
            y: alpha.y().unwrap(),
            received: Arc::new(std::sync::Mutex::new(Vec::new())),
            swap_failures: 0,
        });
        (t, beta_info)
    }

    fn eur(&self) -> &EurPocket {
        self.eur.as_ref().unwrap()
    }

    fn y(&self, i: usize) -> cashu::PublicKey {
        self.alpha_proofs[i].y().unwrap()
    }

    async fn journal(&self, state: MigrationJournalState, evidence_digest: [u8; 32]) {
        let header = MigrationJournalHeader {
            substitute_url: self.substitute_url.clone(),
            substitute_clowder_id: test_other_pub_key(),
            alpha_id: test_pub_key(),
            evidence_digest,
        };
        for (pdb, y) in [(&self.pdb, self.y(0)), (&self.eur().pdb, self.eur().y)] {
            let entry = (y, cashu::SecretKey::generate());
            pdb.put(header.clone(), vec![entry]).await.unwrap();
            pdb.update(vec![y], state.clone()).await.unwrap();
        }
    }

    fn take_sent(&self) -> Vec<SentExchange> {
        std::mem::take(&mut *self.sent.lock().unwrap())
    }

    fn received(&self) -> Amount {
        self.received.lock().unwrap().total_amount().unwrap()
    }

    async fn states(&self) -> HashMap<cashu::PublicKey, MigrationJournalState> {
        let entries = self.pdb.load().await.unwrap();
        entries.into_iter().map(|(y, e)| (y, e.state)).collect()
    }

    fn substitute(&self, fail: Vec<cashu::PublicKey>, landed: bool) -> MockClowderMintConnector {
        self.substitute_at(
            self.substitute_url.clone(),
            test_other_pub_key(),
            [7u8; 32],
            fail,
            landed,
        )
    }

    async fn wallet_with_evidence(&self, evidence_digest: [u8; 32]) -> Arc<RwLock<Wallet>> {
        let wlt = self.wallet(vec![], 0, false).await;
        let substitute: Arc<dyn ClowderMintConnector> = Arc::new(self.substitute_at(
            self.substitute_url.clone(),
            test_other_pub_key(),
            evidence_digest,
            vec![],
            false,
        ));
        wlt.write().await.client_factory = Arc::new(move |_| substitute.clone());
        wlt
    }

    fn substitute_at(
        &self,
        url: url::Url,
        clowder_id: secp256k1::PublicKey,
        evidence_digest: [u8; 32],
        fail: Vec<cashu::PublicKey>,
        landed: bool,
    ) -> MockClowderMintConnector {
        let mut substitute = MockClowderMintConnector::new();
        substitute
            .expect_get_clowder_id()
            .returning(move || Ok(clowder_id));
        let evidence = Arc::new(std::sync::Mutex::new(evidence_digest));
        let current = evidence.clone();
        substitute.expect_get_alpha_offline().returning(move |_| {
            Ok(wire_clowder::OfflineResponse {
                offline: true,
                evidence_digest: Some(*current.lock().unwrap()),
            })
        });
        let (beta_proofs, sent, lost) = (
            self.beta_proofs.clone(),
            self.sent.clone(),
            self.lost.clone(),
        );
        let held = std::sync::Mutex::new(
            HashMap::<cashu::PublicKey, ([u8; 32], Vec<cashu::Proof>)>::new(),
        );
        let lock_secs = self.lock_secs;
        let unanswered = self.unanswered.clone();
        let created = Arc::new(std::sync::Mutex::new(HashSet::<ecash::Id>::new()));
        let creates = created.clone();
        substitute.expect_post_offline_exchange().returning(
            move |fingerprints, hashes, wallet_pk, signature, issuer| {
                let y: cashu::PublicKey = fingerprints[0].y.into();
                let hash = hashes[0];
                if unanswered.contains(&y) {
                    return Err(unreachable_mint());
                }
                let verifies = |digest: &[u8; 32]| {
                    let exchange = bcr_common::wire::exchange::exchange_digest(
                        &test_pub_key(),
                        digest,
                        &fingerprints,
                        &hashes,
                        &wallet_pk,
                    );
                    SECP256K1
                        .verify_schnorr(
                            &signature,
                            &bcr_common::wire::exchange::exchange_message(&exchange),
                            &wallet_pk.x_only_public_key().0,
                        )
                        .is_ok()
                };
                let refused = || {
                    bcr_common::client::mint::Error::InvalidRequest(
                        bcr_common::client::mint::BRError::Unknown,
                    )
                };
                let mut held = held.lock().unwrap();
                let mut evidence = evidence.lock().unwrap();
                let answer = match held.get(&y) {
                    Some((digest, proofs)) if verifies(digest) => Ok(proofs.clone()),
                    Some(_) => Err(refused()),
                    None if fail.contains(&y) || !verifies(&evidence) => Err(refused()),
                    None => {
                        let beta_proof = beta_proofs[&hash].clone();
                        creates.lock().unwrap().insert(beta_proof.keyset_id.into());
                        let proofs = exchange_locked_for(
                            vec![beta_proof],
                            &[hash],
                            wallet_pk,
                            issuer,
                            lock_secs,
                        );
                        held.insert(y, (*evidence, proofs.clone()));
                        match lost.lock().unwrap().remove(&y) {
                            Some(e) => {
                                evidence[0] = evidence[0].wrapping_add(1);
                                Err(e)
                            }
                            None => Ok(proofs),
                        }
                    }
                };
                sent.lock()
                    .unwrap()
                    .push((fingerprints, hashes, wallet_pk, signature));
                answer
            },
        );
        substitute.expect_get_clowder_betas().returning(|| {
            Ok(vec![ClowderBeta {
                url: url::Url::from_str("https://substitute-beta.example").unwrap(),
                clowder_id: test_pub_key(),
            }])
        });
        let (beta_infos, lazy_units) = (self.beta_infos.clone(), self.lazy_units.clone());
        substitute.expect_get_mint_keysets().returning(move || {
            let created = created.lock().unwrap();
            Ok(beta_infos
                .iter()
                .filter(|k| {
                    !lazy_units.contains(&CurrencyUnit::from(k.unit)) || created.contains(&k.id)
                })
                .cloned()
                .collect())
        });
        let swapped = self.received.clone();
        substitute.expect_post_check_state().returning(move |req| {
            let swapped: HashSet<cashu::PublicKey> = swapped
                .lock()
                .unwrap()
                .iter()
                .filter_map(|p| p.y().ok())
                .collect();
            Ok(req
                .ys
                .into_iter()
                .map(|y| cashu::ProofState {
                    y,
                    state: if landed || swapped.contains(&y) {
                        cashu::State::Spent
                    } else {
                        cashu::State::Unspent
                    },
                    witness: None,
                })
                .collect())
        });
        substitute.expect_mint_url().return_const(url);
        substitute
    }

    async fn wallet(
        &self,
        fail: Vec<cashu::PublicKey>,
        swap_failures: usize,
        landed: bool,
    ) -> Arc<RwLock<Wallet>> {
        let mut ctx = wallet_ctx();
        ctx.client
            .expect_mint_url()
            .return_const(url::Url::from_str("https://alpha.example").unwrap());
        ctx.pocket = migration_pocket(
            self.received.clone(),
            Arc::new(std::sync::Mutex::new(swap_failures)),
            Arc::new(std::sync::Mutex::new(Vec::new())),
            landed,
        );
        let pocket_ys = self.pdb.list_all().await.unwrap();
        let mut payment = reclaimable_tx(Amount::ZERO);
        payment.ys = self.alpha_proofs.iter().map(|p| p.y().unwrap()).collect();
        ctx.tx_repo
            .expect_list_txs()
            .returning(move || Ok(vec![payment.clone()]));
        ctx.pocket
            .expect_retain_migratable_proofs()
            .return_once(move |_| Ok(pocket_ys));
        ctx.nostr_transport.expect_relays().return_const(vec![]);
        let wlt = wallet(ctx).await;
        let substitute: Arc<dyn ClowderMintConnector> = Arc::new(self.substitute(fail, landed));
        {
            let mut w = wlt.write().await;
            w.pockets.default_slot_mut().journal = self.pdb.clone();
            if let Some(eur) = &self.eur {
                w.pockets.insert(CurrencyUnit::Eur, eur.slot().await);
            }
            w.client_factory = Arc::new(move |_| substitute.clone());
        }
        wlt
    }

    async fn migrate(&self, wlt: &RwLock<Wallet>) -> Result<url::Url> {
        let cfg = wlt
            .read()
            .await
            .exchange_to_substitute(self.substitute_url.clone())
            .await?;
        Ok(cfg.mint)
    }

    async fn migrated(&self, wlt: &RwLock<Wallet>) -> Arc<RwLock<Wallet>> {
        let wlt = wlt.read().await;
        let cfg = wlt
            .exchange_to_substitute(self.substitute_url.clone())
            .await
            .unwrap();
        let rebuilt = wlt.rebuild(cfg).await.unwrap();
        assert_eq!(rebuilt.read().await.mint_url(), self.substitute_url);
        rebuilt
    }
}

fn migration_pocket(
    received: Arc<std::sync::Mutex<Vec<cashu::Proof>>>,
    failures: Arc<std::sync::Mutex<usize>>,
    lost: Arc<std::sync::Mutex<Vec<cashu::Proof>>>,
    landed: bool,
) -> MockUnitPocket {
    let mut pocket = MockUnitPocket::new();
    let (f, l, r) = (failures.clone(), lost.clone(), received.clone());
    pocket
        .expect_receive_proofs()
        .returning(move |_, _, proofs, _| {
            let mut failures = f.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                if landed {
                    l.lock().unwrap().extend(proofs);
                }
                return Err(Error::Swap("connection reset".into()));
            }
            let amount = proofs.total_amount().unwrap();
            r.lock().unwrap().extend(proofs);
            Ok((amount, vec![], None))
        });
    let (l, r) = (lost.clone(), received.clone());
    pocket.expect_restore_local_proofs().returning(move |_, _| {
        let restored = std::mem::take(&mut *l.lock().unwrap());
        let n = restored.len();
        r.lock().unwrap().extend(restored);
        Ok(crate::pocket::RestoreSummary {
            restored: n,
            rejected: 0,
        })
    });
    let r = received.clone();
    pocket.expect_balance().returning(move |_| {
        Ok(crate::pocket::PocketBalance {
            debit: r.lock().unwrap().total_amount().unwrap(),
            credit: Amount::ZERO,
        })
    });
    pocket.expect_with_beta_provider().returning(move |_| {
        Box::new(migration_pocket(
            received.clone(),
            failures.clone(),
            lost.clone(),
            landed,
        ))
    });
    pocket
}

#[tokio::test]
async fn migrate_resumes_a_partial_exchange_with_the_identical_request() {
    let t = MigrationCtx::new(&[1, 2], &[4]).await;
    let wlt = t.wallet(vec![t.y(0)], 0, false).await;
    let err = t.migrate(&wlt).await.err().unwrap();
    assert!(matches!(err, Error::MigrationIncomplete(1)));
    assert_eq!(
        wlt.read().await.client.mint_url().as_str(),
        "https://alpha.example/"
    );
    assert_eq!(t.received(), Amount::ZERO);
    let first = t.take_sent();
    assert_eq!(first.len(), 2);
    let lost = first.into_iter().find(|s| s.0[0].y == *t.y(0)).unwrap();

    let wlt = t.wallet(vec![], 0, false).await;
    let wlt = t.migrated(&wlt).await;
    assert_eq!(t.take_sent(), vec![lost]);
    assert_eq!(t.received(), Amount::from(3));
    assert!(
        t.received
            .lock()
            .unwrap()
            .iter()
            .all(|p| p.witness.is_some())
    );
    let states = t.states().await;
    assert_eq!(states[&t.y(0)], MigrationJournalState::Swapped);
    assert_eq!(states[&t.y(1)], MigrationJournalState::Swapped);
    assert_eq!(states[&t.y(2)], MigrationJournalState::Held);

    wlt.read().await.finish_migration().await.unwrap();
    assert_eq!(
        t.states().await.into_keys().collect::<Vec<_>>(),
        vec![t.y(2)]
    );
}

struct MovedElection {
    url: url::Url,
    clowder_id: secp256k1::PublicKey,
    evidence_digest: [u8; 32],
}

impl MovedElection {
    fn new() -> Self {
        Self {
            url: url::Url::from_str("https://moved-substitute.example").unwrap(),
            clowder_id: secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng())
                .public_key(),
            evidence_digest: [9u8; 32],
        }
    }

    /// A wallet whose betas now elect this substitute, while the one it journaled refuses `old_fails`
    async fn wallet(
        &self,
        t: &MigrationCtx,
        old_fails: Vec<cashu::PublicKey>,
    ) -> Arc<RwLock<Wallet>> {
        let wlt = t.wallet(vec![], 0, false).await;
        let old: Arc<dyn ClowderMintConnector> = Arc::new(t.substitute(old_fails, false));
        let moved: Arc<dyn ClowderMintConnector> = Arc::new(t.substitute_at(
            self.url.clone(),
            self.clowder_id,
            self.evidence_digest,
            vec![],
            false,
        ));
        let old_url = t.substitute_url.clone();
        wlt.write().await.client_factory = Arc::new(move |url| {
            if url == old_url {
                old.clone()
            } else {
                moved.clone()
            }
        });
        wlt
    }

    async fn migrate(&self, wlt: &RwLock<Wallet>) -> Result<url::Url> {
        let cfg = wlt
            .read()
            .await
            .exchange_to_substitute(self.url.clone())
            .await?;
        Ok(cfg.mint)
    }
}

#[tokio::test]
async fn migration_follows_changed_substitute_before_any_exchange() {
    let t = MigrationCtx::new(&[1, 2], &[4]).await;
    let refused = vec![t.y(0), t.y(1)];
    let wlt = t.wallet(refused.clone(), 0, false).await;
    assert!(matches!(
        t.migrate(&wlt).await.unwrap_err(),
        Error::MigrationIncomplete(2)
    ));
    assert_eq!(t.take_sent().len(), 2);
    let journaled = t.pdb.load().await.unwrap();

    let moved = MovedElection::new();
    let wlt = moved.wallet(&t, refused).await;
    assert_eq!(moved.migrate(&wlt).await.unwrap(), moved.url);
    assert_eq!(t.take_sent().len(), 4);
    assert_eq!(t.received(), Amount::from(3));
    let reheaded = t.pdb.load().await.unwrap();
    assert_eq!(reheaded.len(), journaled.len());
    for (y, entry) in &reheaded {
        let before = &journaled[y];
        assert_eq!(before.header.substitute_url, t.substitute_url);
        assert_eq!(entry.header.substitute_url, moved.url);
        assert_eq!(entry.header.substitute_clowder_id, moved.clowder_id);
        assert_eq!(entry.header.evidence_digest, moved.evidence_digest);
        assert_eq!(entry.header.alpha_id, before.header.alpha_id);
        assert_eq!(entry.proof, before.proof);
        assert_eq!(entry.exchange_key, before.exchange_key);
    }
    assert_eq!(reheaded[&t.y(2)].state, MigrationJournalState::Held);
}

#[tokio::test]
async fn migration_follows_moved_evidence_before_any_exchange() {
    let t = MigrationCtx::new(&[1, 2], &[4]).await;
    let wlt = t.wallet(vec![t.y(0), t.y(1)], 0, false).await;
    assert!(matches!(
        t.migrate(&wlt).await.unwrap_err(),
        Error::MigrationIncomplete(2)
    ));
    let first = t.take_sent();
    let journaled = t.pdb.load().await.unwrap();

    let moved = [8u8; 32];
    let wlt = t.wallet_with_evidence(moved).await;
    assert_eq!(t.migrate(&wlt).await.unwrap(), t.substitute_url);
    let sent = t.take_sent();
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[..2], first[..]);
    assert_eq!(t.received(), Amount::from(3));
    let reheaded = t.pdb.load().await.unwrap();
    for (y, entry) in &reheaded {
        let before = &journaled[y];
        assert_eq!(before.header.evidence_digest, [7u8; 32]);
        assert_eq!(entry.header.evidence_digest, moved);
        assert_eq!(entry.header.substitute_url, before.header.substitute_url);
        assert_eq!(entry.exchange_key, before.exchange_key);
    }
    assert_eq!(reheaded[&t.y(2)].state, MigrationJournalState::Held);
}

#[tokio::test]
async fn migration_follows_moved_evidence_after_an_exchange() {
    let t = MigrationCtx::new(&[1, 2], &[]).await;
    let wlt = t.wallet(vec![t.y(0)], 0, false).await;
    assert!(matches!(
        t.migrate(&wlt).await.unwrap_err(),
        Error::MigrationIncomplete(1)
    ));
    assert!(matches!(
        t.states().await[&t.y(1)],
        MigrationJournalState::Exchanged(_)
    ));
    t.take_sent();

    let moved = [8u8; 32];
    let wlt = t.wallet_with_evidence(moved).await;
    assert_eq!(t.migrate(&wlt).await.unwrap(), t.substitute_url);
    assert_eq!(t.take_sent().len(), 2);
    assert_eq!(t.received(), Amount::from(3));
    let entries = t.pdb.load().await.unwrap();
    assert!(
        entries
            .values()
            .all(|e| e.header.evidence_digest == moved
                && e.header.substitute_url == t.substitute_url)
    );
}

/// The substitute holds the exchange but its answer is lost while the alpha's evidence moves;
/// the next call recovers it with the identical request
async fn lost_answer_keeps_identical_request(lost: bcr_common::client::mint::Error) {
    let t = MigrationCtx::new(&[1], &[]).await;
    t.lost.lock().unwrap().insert(t.y(0), lost);
    let substitute: Arc<dyn ClowderMintConnector> = Arc::new(t.substitute(vec![], false));
    let wallet = async || {
        let wlt = t.wallet(vec![], 0, false).await;
        let substitute = substitute.clone();
        wlt.write().await.client_factory = Arc::new(move |_| substitute.clone());
        wlt
    };

    let wlt = wallet().await;
    assert!(matches!(
        t.migrate(&wlt).await.unwrap_err(),
        Error::MigrationIncomplete(1)
    ));
    let first = t.take_sent();
    assert_eq!(first.len(), 1);
    let entries = t.pdb.load().await.unwrap();
    assert!(
        entries
            .values()
            .all(|e| e.header.evidence_digest == [7u8; 32])
    );

    let wlt = wallet().await;
    assert_eq!(t.migrate(&wlt).await.unwrap(), t.substitute_url);
    assert_eq!(t.take_sent(), first);
    assert_eq!(t.received(), Amount::from(1));
}

#[tokio::test]
async fn migration_lost_answer_keeps_identical_request() {
    let unreachable = reqwest::get("http://127.0.0.1:1/").await.unwrap_err();
    lost_answer_keeps_identical_request(bcr_common::client::mint::Error::Reqwest(unreachable))
        .await;
}

#[tokio::test]
async fn migration_gateway_timeout_keeps_identical_request() {
    lost_answer_keeps_identical_request(bcr_common::client::mint::Error::Internal(
        "upstream request timeout".to_string(),
    ))
    .await;
}

#[tokio::test]
async fn migration_keeps_substitute_after_an_exchange() {
    let t = MigrationCtx::new(&[1, 2], &[]).await;
    let wlt = t.wallet(vec![t.y(0)], 0, false).await;
    assert!(matches!(
        t.migrate(&wlt).await.unwrap_err(),
        Error::MigrationIncomplete(1)
    ));
    t.take_sent();

    let moved = MovedElection::new();
    let wlt = moved.wallet(&t, vec![t.y(0)]).await;
    assert!(matches!(
        moved.migrate(&wlt).await.unwrap_err(),
        Error::MigrationIncomplete(1)
    ));
    assert_eq!(t.take_sent().len(), 1);
    let entries = t.pdb.load().await.unwrap();
    assert!(
        entries
            .values()
            .all(|e| e.header.substitute_url == t.substitute_url)
    );
    assert!(matches!(
        entries[&t.y(1)].state,
        MigrationJournalState::Exchanged(_)
    ));
}

#[tokio::test]
async fn exchange_lock_unanswered_kept_when_protest_unresolved() {
    let s = unanswered_lock_swap().await;
    let alpha = recovery_alpha(&s, false, Some(cashu::State::Spent));
    let beta = recovery_beta(&s, Some(wire_common::ProtestStatus::Rabid));
    connect_recovery(&s, alpha, beta).await;

    let refunded = refund_after_locktime(&s).await;
    assert_unanswered_lock_swap_kept(&s, refunded).await;
}

#[tokio::test]
async fn exchange_lock_unanswered_commitment_survives_expiry_until_locked() {
    let s = unanswered_lock_swap().await;
    let wlt = s.wlt.read().await;
    let slot = wlt.pockets.default_slot();
    let check = || {
        slot.pocket
            .check_pending_commitments(u64::MAX, wlt.client.clone())
    };
    check().await.unwrap();
    assert_eq!(s.fx.pdb.list_commitments().await.unwrap().len(), 1);

    let mut record = s.record.clone();
    record.locked_proofs = Some(s.fx.alpha_proofs.clone());
    s.fx.pdb.store_exchange_record(record).await.unwrap();
    check().await.unwrap();
    assert!(s.fx.pdb.list_commitments().await.unwrap().is_empty());
}

async fn receive_through_online_exchange(unit: CurrencyUnit, store_succeeds: bool) -> Result<Uuid> {
    let mut ctx = wallet_ctx();
    let wallet_mint = url::Url::from_str("https://wallet-mint.test").unwrap();
    let alpha_url = url::Url::from_str("https://alpha.test").unwrap();
    let alpha_beta_url = url::Url::from_str("https://alpha-beta.test").unwrap();
    let (info, keyset) = test_keyset(unit.clone(), [7; 32], None);
    let kid = info.id;
    let k_infos = HashMap::from([(kid, info)]);
    let alpha_proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8)]);

    ctx.client
        .expect_mint_url()
        .return_const(wallet_mint.clone());
    ctx.client.expect_get_alpha_offline().returning(|_| {
        Ok(wire_clowder::OfflineResponse {
            offline: false,
            evidence_digest: None,
        })
    });
    ctx.client
        .expect_post_online_exchange()
        .times(1)
        .returning(|locked, _| Ok(locked));
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.tx_repo
        .expect_store_tx()
        .returning(|tx| Ok((tx.id, true)));

    let mut seq = mockall::Sequence::new();
    let keyset_for_lock = keyset.clone();
    ctx.pocket
        .expect_lock_exchange()
        .times(1)
        .in_sequence(&mut seq)
        .returning(move |_, _, _, _, _| {
            Ok(core_tests::generate_random_ecash_proofs(
                &keyset_for_lock,
                &[Amount::from(8)],
            ))
        });
    ctx.pocket
        .expect_receive_proofs()
        .times(1)
        .in_sequence(&mut seq)
        .returning(move |_, _, proofs, _| {
            if store_succeeds {
                Ok((
                    Amount::from(8),
                    proofs.iter().map(|p| p.y().unwrap()).collect(),
                    None,
                ))
            } else {
                Err(Error::Swap("store failed".into()))
            }
        });
    ctx.pocket
        .expect_delete_exchange_record()
        .times(usize::from(store_succeeds))
        .in_sequence(&mut seq)
        .returning(|_| Ok(()));

    let mut alpha_client = MockClowderMintConnector::new();
    let beta_url = alpha_beta_url.clone();
    alpha_client.expect_get_clowder_betas().returning(move || {
        Ok(vec![ClowderBeta {
            url: beta_url.clone(),
            clowder_id: test_pub_key(),
        }])
    });
    alpha_client
        .expect_get_mint_keysets()
        .returning(move || Ok(k_infos.values().cloned().collect()));
    alpha_client
        .expect_get_mint_keyset()
        .with(mockall::predicate::eq(kid))
        .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&keyset, None)));
    let alpha_client: Arc<dyn ClowderMintConnector> = Arc::new(alpha_client);
    let mut alpha_beta = MockClowderMintConnector::new();
    setup_attestation_mock(&mut alpha_beta);
    let alpha_beta: Arc<dyn ClowderMintConnector> = Arc::new(alpha_beta);

    let missing = (unit != CurrencyUnit::Sat)
        .then(|| maintenance_test_slot(std::mem::replace(&mut ctx.pocket, MockUnitPocket::new())));
    let wlt = wallet(ctx).await;
    if let Some(slot) = missing {
        let slot = std::sync::Mutex::new(Some(slot));
        let opened = unit.clone();
        wlt.write().await.pocket_factory = Arc::new(move |unit, _| {
            assert_eq!(unit, &opened);
            Ok(slot.lock().unwrap().take().expect("opened once"))
        });
    }
    let factory_alpha_url = alpha_url.clone();
    wlt.write().await.client_factory = Arc::new(move |url| {
        if url == factory_alpha_url {
            alpha_client.clone()
        } else {
            alpha_beta.clone()
        }
    });

    let path = ConnectedMintsResponse {
        mints: vec![
            wire_clowder::ConnectedMintResponse {
                mint: alpha_url.clone(),
                clowder: url::Url::from_str("https://clowder-alpha.test").unwrap(),
                node_id: test_other_pub_key(),
            },
            wire_clowder::ConnectedMintResponse {
                mint: wallet_mint,
                clowder: url::Url::from_str("https://clowder-wallet.test").unwrap(),
                node_id: test_pub_key(),
            },
        ],
    };
    let now = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
    wlt.read()
        .await
        ._receive_proofs(
            &HashMap::new(),
            alpha_proofs,
            unit,
            alpha_url,
            Some((path, HashMap::new())),
            now,
            None,
            PaymentType::Token,
            TransactionStatus::Settled,
            None,
            None,
            None,
        )
        .await
}

#[tokio::test]
async fn exchange_record_deleted_after_exchanged_proofs_are_stored() {
    receive_through_online_exchange(CurrencyUnit::Sat, true)
        .await
        .expect("receive through online exchange works");
}

#[tokio::test]
async fn foreign_proofs_open_the_pocket_of_a_unit_the_mint_does_not_offer_yet() {
    receive_through_online_exchange(CurrencyUnit::Eur, true)
        .await
        .expect("receive in a new unit works");
}

#[tokio::test]
async fn exchange_record_kept_when_exchanged_proofs_fail_to_store() {
    assert!(
        receive_through_online_exchange(CurrencyUnit::Sat, false)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn migrate_swaps_into_a_keyset_the_exchange_created() {
    let mut t = MigrationCtx::new(&[1, 2], &[]).await;
    t.lazy_units = vec![CurrencyUnit::Sat];
    let wlt = t.wallet(vec![], 0, false).await;
    t.migrated(&wlt).await;
    assert_eq!(t.received(), Amount::from(3));
}

#[tokio::test]
async fn migrate_resumes_a_failed_swap_without_a_second_exchange() {
    let t = MigrationCtx::new(&[8, 16], &[]).await;
    let wlt = t.wallet(vec![], 1, false).await;
    let err = t.migrate(&wlt).await.err().unwrap();
    assert!(matches!(err, Error::MigrationIncomplete(2)));
    assert_eq!(wlt.read().await.clowder_id, test_pub_key());
    assert_eq!(t.take_sent().len(), 2);
    assert_eq!(t.received(), Amount::ZERO);

    let wlt = t.wallet(vec![], 0, false).await;
    let wlt = t.migrated(&wlt).await;
    assert!(t.take_sent().is_empty());
    assert_eq!(wlt.read().await.clowder_id, test_other_pub_key());
    assert_eq!(t.received(), Amount::from(24));
    wlt.read().await.finish_migration().await.unwrap();
    assert!(t.pdb.load().await.unwrap().is_empty());
}

#[tokio::test]
async fn migrate_failed_swap_restores_unidentified_betas_as_attesters() {
    let t = MigrationCtx::new(&[8, 16], &[]).await;
    let wlt = t.wallet(vec![], 1, false).await;
    {
        let mut w = wlt.write().await;
        w.betas = vec![(
            WalletBeta {
                url: url::Url::from_str("https://unidentified.example").unwrap(),
                clowder_id: None,
            },
            Arc::new(MockClowderMintConnector::new()),
        )];
    }
    let err = t.migrate(&wlt).await.unwrap_err();
    assert!(matches!(err, Error::MigrationIncomplete(2)));
}

#[tokio::test]
async fn migrate_resumes_issued_proofs_inside_the_hop_margin() {
    let mut t = MigrationCtx::new(&[8, 16], &[]).await;
    t.lock_secs = 300;
    let wlt = t.wallet(vec![], 1, false).await;
    let err = t.migrate(&wlt).await.err().unwrap();
    assert!(matches!(err, Error::MigrationIncomplete(2)));

    let wlt = t.wallet(vec![], 0, false).await;
    t.migrated(&wlt).await;
    assert_eq!(t.received(), Amount::from(24));
}

#[tokio::test]
async fn migrate_of_only_held_payments_is_found_again() {
    let t = MigrationCtx::new(&[], &[4]).await;
    let wlt = t.wallet(vec![], 0, false).await;
    let wlt = t.migrated(&wlt).await;
    assert!(wlt.read().await.has_migration_entries().await.unwrap());
}

#[tokio::test]
async fn migrate_lost_swap_response_is_not_swapped_again() {
    let t = MigrationCtx::new(&[8], &[]).await;
    let wlt = t.wallet(vec![], 1, true).await;
    t.migrated(&wlt).await;
    assert_eq!(t.received(), Amount::from(8));
    assert_eq!(t.states().await[&t.y(0)], MigrationJournalState::Swapped);
}

#[tokio::test]
async fn reclaim_tx_reclaims_a_held_payment_at_the_substitute() {
    let t = MigrationCtx::new(&[8], &[4]).await;
    let wlt = t.wallet(vec![], 0, false).await;
    let wlt = t.migrated(&wlt).await;
    wlt.read().await.finish_migration().await.unwrap();
    assert_eq!(t.take_sent().len(), 1);

    let mut tx = reclaimable_tx(Amount::from(4));
    tx.ys = vec![t.y(1)];
    let tx_id = tx.id;
    let mut tx_repo = MockTransactionRepository::new();
    tx_repo.expect_load_tx().returning(only_stored(tx));
    tx_repo
        .expect_store_tx()
        .times(1)
        .returning(|tx| Ok((tx.id, true)));
    tx_repo
        .expect_update_status()
        .times(1)
        .returning(|_, _| Ok(None));
    tx_repo
        .expect_link_txs()
        .times(1)
        .returning(|_, _, _| Ok(()));
    wlt.write().await.tx_repo = Arc::new(tx_repo);

    assert_eq!(
        wlt.read().await.reclaim_tx(tx_id).await.unwrap(),
        Amount::from(4)
    );
    let sent = t.take_sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0[0].y, *t.y(1));
    assert_eq!(t.received(), Amount::from(12));
    assert!(t.pdb.load().await.unwrap().is_empty());
}

#[tokio::test]
async fn migrate_again_while_a_payment_of_the_last_outage_is_held() {
    let t = MigrationCtx::new(&[8], &[4]).await;
    let wlt = t.wallet(vec![], 0, false).await;
    let wlt = t.migrated(&wlt).await;
    wlt.read().await.finish_migration().await.unwrap();
    t.take_sent();

    let wlt = t.wallet(vec![], 0, false).await;
    wlt.write().await.clowder_id = test_other_pub_key();
    let wlt = t.migrated(&wlt).await;
    wlt.read().await.finish_migration().await.unwrap();
    assert!(t.take_sent().is_empty());
    assert_eq!(
        t.states().await,
        HashMap::from([(t.y(1), MigrationJournalState::Held)])
    );
}

#[tokio::test]
async fn finish_migration_recovers_a_held_swap_input_that_no_payment_owns() {
    let t = MigrationCtx::new(&[8], &[4]).await;
    let wlt = t.wallet(vec![], 0, false).await;
    let wlt = t.migrated(&wlt).await;
    t.take_sent();
    let mut minted = reclaimable_tx(Amount::ZERO);
    minted.direction = TransactionDirection::Incoming;
    minted.status = TransactionStatus::Settled;
    minted.ys = t.alpha_proofs.iter().map(|p| p.y().unwrap()).collect();
    let mut tx_repo = MockTransactionRepository::new();
    tx_repo
        .expect_list_txs()
        .returning(move || Ok(vec![minted.clone()]));
    wlt.write().await.tx_repo = Arc::new(tx_repo);
    wlt.read().await.finish_migration().await.unwrap();
    let sent = t.take_sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0[0].y, *t.y(1));
    assert_eq!(t.received(), Amount::from(12));
    assert!(t.pdb.load().await.unwrap().is_empty());
}

#[tokio::test]
async fn finish_migration_recovers_held_inputs_after_the_evidence_moved() {
    let t = MigrationCtx::new(&[8], &[4]).await;
    let wlt = t.wallet(vec![], 0, false).await;
    let wlt = t.migrated(&wlt).await;
    t.take_sent();
    let moved = [8u8; 32];
    let mut tx_repo = MockTransactionRepository::new();
    tx_repo.expect_list_txs().returning(|| Ok(vec![]));
    {
        let mut w = wlt.write().await;
        w.tx_repo = Arc::new(tx_repo);
        w.client = Arc::new(t.substitute_at(
            t.substitute_url.clone(),
            test_other_pub_key(),
            moved,
            vec![],
            false,
        ));
    }
    wlt.read().await.finish_migration().await.unwrap();
    assert_eq!(t.take_sent().len(), 2);
    assert_eq!(t.received(), Amount::from(12));
    assert!(t.pdb.load().await.unwrap().is_empty());
}

#[tokio::test]
async fn finish_migration_retries_the_swap_of_an_exchanged_held_input() {
    let t = MigrationCtx::new(&[], &[4]).await;
    let wlt = t.wallet(vec![], 1, false).await;
    let wlt = t.migrated(&wlt).await;
    let mut tx_repo = MockTransactionRepository::new();
    tx_repo.expect_list_txs().returning(|| Ok(vec![]));
    wlt.write().await.tx_repo = Arc::new(tx_repo);
    assert!(wlt.read().await.finish_migration().await.is_err());
    assert!(matches!(
        t.states().await[&t.y(0)],
        MigrationJournalState::Exchanged(_)
    ));
    assert_eq!(t.received(), Amount::ZERO);
    assert_eq!(
        wlt.read()
            .await
            .balance()
            .await
            .unwrap()
            .default_balance()
            .total,
        Amount::from(4)
    );
    wlt.read().await.finish_migration().await.unwrap();
    assert_eq!(t.received(), Amount::from(4));
    assert!(t.pdb.load().await.unwrap().is_empty());
}

fn units_of(wlt: &Wallet) -> Vec<CurrencyUnit> {
    wlt.pockets.units().collect()
}

fn no_open_txs() -> Arc<MockTransactionRepository> {
    let mut tx_repo = MockTransactionRepository::new();
    tx_repo.expect_list_txs().returning(|| Ok(vec![]));
    Arc::new(tx_repo)
}

#[tokio::test]
async fn migrate_moves_every_unit_the_substitute_offers() {
    let (mut t, eur_info) = MigrationCtx::sat_and_eur().await;
    t.beta_infos.push(eur_info);
    let wlt = t.wallet(vec![], 0, false).await;
    let wlt = t.migrated(&wlt).await;
    assert_eq!(t.received(), Amount::from(8));
    assert_eq!(t.eur().received(), Amount::from(16));
    assert_eq!(
        units_of(&*wlt.read().await),
        [CurrencyUnit::Sat, CurrencyUnit::Eur]
    );
}

#[tokio::test]
async fn migrate_moves_a_unit_the_substitute_does_not_offer_yet() {
    let (mut t, eur_info) = MigrationCtx::sat_and_eur().await;
    t.beta_infos.push(eur_info);
    t.lazy_units = vec![CurrencyUnit::Eur];
    let wlt = t.wallet(vec![], 0, false).await;
    let wlt = t.migrated(&wlt).await;
    assert_eq!(t.received(), Amount::from(8));
    assert_eq!(t.eur().received(), Amount::from(16));
    assert_eq!(
        units_of(&*wlt.read().await),
        [CurrencyUnit::Sat, CurrencyUnit::Eur]
    );
}

#[tokio::test]
async fn migrate_leaves_a_unit_behind_until_the_substitute_takes_it() {
    let (mut t, eur_info) = MigrationCtx::sat_and_eur().await;
    t.beta_infos.push(eur_info);
    t.lazy_units = vec![CurrencyUnit::Eur];
    let eur_y = t.eur().y;
    let wlt = t.wallet(vec![eur_y], 0, false).await;
    let wlt = t.migrated(&wlt).await;
    assert_eq!(t.received(), Amount::from(8));
    assert_eq!(t.eur().received(), Amount::ZERO);
    assert_eq!(t.eur().state().await, MigrationJournalState::Held);

    {
        let mut w = wlt.write().await;
        w.tx_repo = no_open_txs();
        w.client = Arc::new(t.substitute(vec![], false));
    }
    wlt.read().await.finish_migration().await.unwrap();
    assert_eq!(t.eur().received(), Amount::from(16));
    assert_eq!(t.received(), Amount::from(8));
}

#[tokio::test]
async fn migrate_refreshes_the_evidence_while_a_unit_not_offered_is_unanswered() {
    let (mut t, eur_info) = MigrationCtx::sat_and_eur().await;
    t.beta_infos.push(eur_info);
    t.lazy_units = vec![CurrencyUnit::Eur];
    t.unanswered = vec![t.eur().y];
    t.journal(MigrationJournalState::Pending, [9u8; 32]).await;
    let wlt = t.wallet(vec![], 0, false).await;
    t.migrated(&wlt).await;
    assert_eq!(t.received(), Amount::from(8));
    assert_eq!(t.eur().state().await, MigrationJournalState::Held);
}

#[tokio::test]
async fn held_proofs_of_a_unit_are_recovered_while_another_unit_fails() {
    let (mut t, eur_info) = MigrationCtx::sat_and_eur().await;
    t.beta_infos.push(eur_info);
    t.journal(MigrationJournalState::Held, [7u8; 32]).await;
    let wlt = t.wallet(vec![], usize::MAX, false).await;
    {
        let mut w = wlt.write().await;
        w.tx_repo = no_open_txs();
        w.client = Arc::new(t.substitute(vec![], false));
    }
    assert!(wlt.read().await.recover_held().await.is_err());
    assert_eq!(t.eur().received(), Amount::from(16));
}

#[tokio::test]
async fn migrate_moves_the_default_unit_the_substitute_does_not_offer_yet() {
    let (mut t, eur_info) = MigrationCtx::sat_and_eur().await;
    t.beta_infos.push(eur_info);
    t.lazy_units = vec![CurrencyUnit::Sat];
    let refused = t.wallet(vec![t.y(0)], 0, false).await;
    assert!(matches!(
        t.migrate(&refused).await,
        Err(Error::MigrationIncomplete(1))
    ));
    let wlt = t.wallet(vec![], 0, false).await;
    t.migrated(&wlt).await;
    assert_eq!(t.received(), Amount::from(8));
    assert_eq!(t.eur().received(), Amount::from(16));
}

#[tokio::test]
async fn finish_migration_swaps_the_unit_whose_swap_failed_during_the_move() {
    let (mut t, eur_info) = MigrationCtx::sat_and_eur().await;
    t.beta_infos.push(eur_info);
    t.eur.as_mut().unwrap().swap_failures = 1;
    let wlt = t.wallet(vec![], 0, false).await;
    let wlt = t.migrated(&wlt).await;
    assert_eq!(t.received(), Amount::from(8));
    assert_eq!(t.eur().received(), Amount::ZERO);
    assert_eq!(t.take_sent().len(), 2);

    wlt.write().await.tx_repo = no_open_txs();
    wlt.read().await.finish_migration().await.unwrap();
    assert!(t.take_sent().is_empty());
    assert_eq!(t.eur().received(), Amount::from(16));
    assert_eq!(t.received(), Amount::from(8));
}

#[tokio::test]
async fn migrate_resumes_a_rehead_interrupted_between_two_pockets() {
    let (mut t, eur_info) = MigrationCtx::sat_and_eur().await;
    t.beta_infos.push(eur_info);
    let reheaded = MigrationJournalHeader {
        substitute_url: t.substitute_url.clone(),
        substitute_clowder_id: test_other_pub_key(),
        alpha_id: test_pub_key(),
        evidence_digest: [7u8; 32],
    };
    let stale = MigrationJournalHeader {
        substitute_url: url::Url::from_str("https://gone.example").unwrap(),
        ..reheaded.clone()
    };
    let entry = |y| vec![(y, cashu::SecretKey::generate())];
    t.pdb.put(reheaded, entry(t.y(0))).await.unwrap();
    t.eur().pdb.put(stale, entry(t.eur().y)).await.unwrap();

    let wlt = t.wallet(vec![], 0, false).await;
    t.migrated(&wlt).await;
    assert_eq!(t.received(), Amount::from(8));
    assert_eq!(t.eur().received(), Amount::from(16));
}

#[tokio::test]
async fn balance_read_while_a_held_input_is_marked_swapped_counts_it_once() {
    let t = MigrationCtx::new(&[], &[4]).await;
    let wlt = t.wallet(vec![], 1, false).await;
    let wlt = t.migrated(&wlt).await;
    let mut tx_repo = MockTransactionRepository::new();
    tx_repo.expect_list_txs().returning(|| Ok(vec![]));
    let journal = GatedJournal::new(t.pdb.clone());
    {
        let mut w = wlt.write().await;
        w.tx_repo = Arc::new(tx_repo);
        w.pockets.default_slot_mut().journal = journal.clone();
    }
    assert!(wlt.read().await.finish_migration().await.is_err());

    let swap = pause(&journal.before_swapped);
    let finishing = wlt.clone();
    let finish = tokio::spawn(async move { finishing.read().await.finish_migration().await });
    swap.entered.await.unwrap();
    let load = pause(&journal.on_load);
    let reading = wlt.clone();
    let balance = tokio::spawn(async move { reading.read().await.balance().await });
    load.entered.await.unwrap();
    swap.release.send(()).unwrap();
    finish.await.unwrap().unwrap();
    load.release.send(()).unwrap();

    assert_eq!(
        balance.await.unwrap().unwrap().default_balance().total,
        Amount::from(4)
    );
}

#[tokio::test]
async fn a_unit_the_mint_does_not_list_leaves_the_other_balances_readable() {
    let (info, _) = test_keyset(CurrencyUnit::Eur, [7; 32], None);
    let mut sat = MockUnitPocket::new();
    sat.expect_balance()
        .returning(|_| Ok(crate::pocket::PocketBalance::default()));
    sat.expect_dev_mode_detailed_balance()
        .returning(|_| Ok(HashMap::new()));
    let mut eur = MockUnitPocket::new();
    eur.expect_balance()
        .returning(move |_| Err(Error::UnknownKeysetId(info.id)));
    eur.expect_dev_mode_detailed_balance()
        .returning(move |_| Err(Error::UnknownKeysetId(info.id)));
    let mut ctx = wallet_ctx();
    ctx.pocket = sat;
    ctx.journal.expect_load().returning(|| Ok(HashMap::new()));
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    let wlt = wallet(ctx).await;
    let mut slot = maintenance_test_slot(eur);
    let mut journal = MockMigrationJournalRepository::new();
    journal.expect_load().returning(|| Ok(HashMap::new()));
    slot.journal = Arc::new(journal);
    wlt.write().await.pockets.insert(CurrencyUnit::Eur, slot);

    let wlt = wlt.read().await;
    let balances = wlt.balance().await.unwrap();

    assert_eq!(balances.default_balance().total, Amount::ZERO);
    assert!(!balances.by_unit().contains_key(&CurrencyUnit::Eur));
    assert!(wlt.dev_mode_detailed_balance().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_unit_the_mint_added_stays_in_the_balance_while_the_mint_is_unreachable() {
    let (info, _) = test_keyset(CurrencyUnit::Eur, [7; 32], None);
    let kid = info.id;
    let mut ctx = wallet_ctx();
    let mut fetched = Some(vec![info]);
    ctx.client
        .expect_get_mint_keysets()
        .returning(move || fetched.take().ok_or_else(unreachable_mint));
    let wlt = wallet(ctx).await;
    let mut eur = MockUnitPocket::new();
    eur.expect_balance().returning(move |infos| {
        infos
            .get(&kid)
            .map(|_| crate::pocket::PocketBalance::default())
            .ok_or(Error::UnknownKeysetId(kid))
    });
    let mut slot = maintenance_test_slot(eur);
    let mut journal = MockMigrationJournalRepository::new();
    journal.expect_load().returning(|| Ok(HashMap::new()));
    slot.journal = Arc::new(journal);
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Eur,
        PocketSlots::from([(CurrencyUnit::Eur, slot)]),
    );

    let wlt = wlt.read().await;
    for _ in 0..2 {
        wlt.balance().await.unwrap();
        assert!(
            wlt.get_wallet_mint_keyset_infos()
                .await
                .unwrap()
                .contains_key(&kid)
        );
    }
}

#[tokio::test]
async fn wallet_reports_balances_by_unit() {
    let wlt = wallet(wallet_ctx()).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Eur,
        PocketSlots::from([
            (CurrencyUnit::Sat, balance_test_slot(100, 50, vec![])),
            (CurrencyUnit::Eur, balance_test_slot(200, 300, vec![])),
        ]),
    );
    let balances = wlt.read().await.balance().await.unwrap();
    assert_eq!(balances.by_unit().len(), 2);

    let sat = &balances.by_unit()[&CurrencyUnit::Sat];
    assert_eq!(sat.debit, Amount::from(100));
    assert_eq!(sat.credit, Amount::from(50));
    assert_eq!(sat.total, Amount::from(150));

    let eur = &balances.by_unit()[&CurrencyUnit::Eur];
    assert_eq!(eur.debit, Amount::from(200));
    assert_eq!(eur.credit, Amount::from(300));
    assert_eq!(eur.total, Amount::from(500));
    assert_eq!(balances.default_unit(), &CurrencyUnit::Eur);
    assert_eq!(balances.default_balance().total, Amount::from(500));
}

#[tokio::test]
async fn wallet_reports_empty_pocket_balance() {
    let wlt = wallet(wallet_ctx()).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Eur,
        PocketSlots::from([
            (CurrencyUnit::Sat, balance_test_slot(100, 50, vec![])),
            (CurrencyUnit::Eur, balance_test_slot(0, 0, vec![])),
        ]),
    );

    let balances = wlt.read().await.balance().await.unwrap();
    assert_eq!(balances.by_unit().len(), 2);

    let sat = &balances.by_unit()[&CurrencyUnit::Sat];
    assert_eq!(sat.debit, Amount::from(100));
    assert_eq!(sat.credit, Amount::from(50));
    assert_eq!(sat.total, Amount::from(150));

    let eur = &balances.by_unit()[&CurrencyUnit::Eur];
    assert_eq!(eur.debit, Amount::ZERO);
    assert_eq!(eur.credit, Amount::ZERO);
    assert_eq!(eur.total, Amount::ZERO);
    assert_eq!(balances.default_unit(), &CurrencyUnit::Eur);
    assert_eq!(balances.default_balance().total, Amount::ZERO);
}

#[tokio::test]
async fn wallet_balances_include_only_their_own_journal() {
    let future_expiry = time::OffsetDateTime::now_utc().unix_timestamp() as u64 + 86400;
    let (sat_info, sat_entry) = balance_test_journal_entry(CurrencyUnit::Sat, [3; 32], 8, None);
    let (eur_info, eur_entry) =
        balance_test_journal_entry(CurrencyUnit::Eur, [4; 32], 16, Some(future_expiry));
    let wlt = wallet(wallet_ctx()).await;
    {
        let mut w = wlt.write().await;
        *w.mint_keyset_infos.get_mut().unwrap() =
            HashMap::from([(sat_info.id, sat_info), (eur_info.id, eur_info)]);
        w.pockets = Pockets::new(
            CurrencyUnit::Sat,
            PocketSlots::from([
                (
                    CurrencyUnit::Sat,
                    balance_test_slot(100, 50, vec![sat_entry]),
                ),
                (
                    CurrencyUnit::Eur,
                    balance_test_slot(200, 300, vec![eur_entry]),
                ),
            ]),
        );
    }

    let balances = wlt.read().await.balance().await.unwrap();
    assert_eq!(balances.by_unit().len(), 2);

    let sat = &balances.by_unit()[&CurrencyUnit::Sat];
    assert_eq!(sat.debit, Amount::from(108));
    assert_eq!(sat.credit, Amount::from(50));
    assert_eq!(sat.total, Amount::from(158));

    let eur = &balances.by_unit()[&CurrencyUnit::Eur];
    assert_eq!(eur.debit, Amount::from(200));
    assert_eq!(eur.credit, Amount::from(316));
    assert_eq!(eur.total, Amount::from(516));
}

#[tokio::test]
async fn restore_local_proofs_visits_all_pockets() {
    let mut ctx = wallet_ctx();
    ctx.client
        .expect_get_mint_keysets()
        .times(1)
        .returning(|| Ok(vec![]));
    let mut sat = MockUnitPocket::new();
    sat.expect_restore_local_proofs()
        .times(1)
        .returning(|_, _| {
            Ok(RestoreSummary {
                restored: 3,
                rejected: 1,
            })
        });
    let mut eur = MockUnitPocket::new();
    eur.expect_restore_local_proofs()
        .times(1)
        .returning(|_, _| {
            Ok(RestoreSummary {
                restored: 5,
                rejected: 2,
            })
        });
    let wlt = wallet(ctx).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (CurrencyUnit::Sat, maintenance_test_slot(sat)),
            (CurrencyUnit::Eur, maintenance_test_slot(eur)),
        ]),
    );
    let summary = wlt.read().await.restore_local_proofs().await.unwrap();
    assert_eq!(summary.restored, 8);
    assert_eq!(summary.rejected, 3);
}

#[tokio::test]
async fn maintenance_jobs_visit_all_pockets() {
    fn pocket(cleaned: usize, refunded: usize) -> MockUnitPocket {
        let mut pocket = MockUnitPocket::new();
        pocket
            .expect_clean_up_spent_proofs()
            .times(1)
            .returning(move |_| Ok(cleaned));
        pocket
            .expect_refund_expired_exchanges()
            .times(1)
            .withf(|tstamp, _| *tstamp == 123)
            .returning(move |_, _| Ok(refunded));
        pocket
    }

    let wlt = wallet(wallet_ctx()).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (CurrencyUnit::Sat, maintenance_test_slot(pocket(2, 3))),
            (CurrencyUnit::Eur, maintenance_test_slot(pocket(4, 5))),
        ]),
    );

    let w = wlt.read().await;
    assert_eq!(w.clean_up_spent_proofs().await.unwrap(), 6);
    assert_eq!(w.refund_expired_exchanges(123).await.unwrap(), 8);
}

#[tokio::test]
async fn spent_proof_cleanup_continues_after_pocket_failure() {
    let mut sat = MockUnitPocket::new();
    sat.expect_clean_up_spent_proofs()
        .times(1)
        .returning(|_| Err(Error::Swap("cleanup failed".to_owned())));
    let mut eur = MockUnitPocket::new();
    eur.expect_clean_up_spent_proofs()
        .times(1)
        .returning(|_| Ok(3));
    let wlt = wallet(wallet_ctx()).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (CurrencyUnit::Sat, maintenance_test_slot(sat)),
            (CurrencyUnit::Eur, maintenance_test_slot(eur)),
        ]),
    );
    let result = wlt.read().await.clean_up_spent_proofs().await;
    assert!(matches!(result, Err(Error::Swap(_))));
}

#[tokio::test]
async fn pending_commitments_are_processed_per_pocket() {
    let mut ctx = wallet_ctx();
    let commitment = cashu::SecretKey::generate().sign(&[0u8; 32]).unwrap();
    let tx = Transaction {
        unit: CurrencyUnit::Eur,
        direction: TransactionDirection::Incoming,
        status: TransactionStatus::Settled,
        ..reclaimable_tx(Amount::from(10))
    };
    ctx.tx_repo.expect_load_tx().times(1).returning(|id| {
        Err(bcr_wallet_persistence::error::Error::TransactionNotFound(
            id,
        ))
    });
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .withf(|tx| tx.unit == CurrencyUnit::Eur)
        .returning(|tx| Ok((tx.id, true)));
    let mut sat = MockUnitPocket::new();
    sat.expect_check_pending_commitments()
        .times(1)
        .returning(|_, _| Ok(vec![]));
    let mut eur = MockUnitPocket::new();
    eur.expect_check_pending_commitments()
        .times(1)
        .returning(move |_, _| Ok(vec![(tx.clone(), commitment)]));
    eur.expect_delete_swap_commitment()
        .times(1)
        .withf(move |sig| *sig == commitment)
        .return_const(());
    let wlt = wallet(ctx).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (CurrencyUnit::Sat, maintenance_test_slot(sat)),
            (CurrencyUnit::Eur, maintenance_test_slot(eur)),
        ]),
    );
    wlt.read().await.check_pending_commitments().await.unwrap();
}

#[tokio::test]
async fn swap_exchanged_lost_response_already_restored_counts_as_swapped() {
    let (info, keyset) = core_tests::generate_random_ecash_keyset();
    let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8)]);
    let mut ctx = wallet_ctx();
    ctx.nostr_transport.expect_relays().return_const(vec![]);
    ctx.pocket
        .expect_receive_proofs()
        .returning(|_, _, _, _| Err(Error::Swap("connection reset".into())));
    ctx.pocket
        .expect_restore_local_proofs()
        .times(1)
        .returning(|_, _| Ok(crate::pocket::RestoreSummary::default()));
    let wlt = wallet(ctx).await;
    let mut substitute = MockClowderMintConnector::new();
    substitute.expect_post_check_state().returning(|req| {
        Ok(req
            .ys
            .into_iter()
            .map(|y| cashu::ProofState {
                y,
                state: cashu::State::Spent,
                witness: None,
            })
            .collect())
    });
    let info: ecash::KeySetInfo = info.into();
    let keysets_info = HashMap::from([(info.id, info)]);

    let w = wlt.read().await;
    let amount = w
        .swap_exchanged(
            w.pockets.default_slot().pocket.as_ref(),
            Arc::new(substitute),
            &keysets_info,
            proofs,
            w.swap_config(),
        )
        .await
        .unwrap();
    assert_eq!(amount, Amount::from(8));
}

#[tokio::test]
async fn protest_swap_routes_to_owning_pocket() {
    let mut ctx = wallet_ctx();
    let commitment = cashu::SecretKey::generate().sign(&[0u8; 32]).unwrap();
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::parse("https://mint.test").unwrap());
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .withf(|tx| {
            tx.unit == CurrencyUnit::Eur
                && tx.amount == Amount::from(10)
                && tx.payment_type == PaymentType::Swap
                && tx.status == TransactionStatus::Settled
        })
        .returning(|tx| Ok((tx.id, true)));
    let mut sat = MockUnitPocket::new();
    sat.expect_has_commitment().returning(|_| Ok(false));
    let mut eur = MockUnitPocket::new();
    eur.expect_has_commitment()
        .times(1)
        .withf(move |sig| *sig == commitment)
        .returning(|_| Ok(true));
    eur.expect_protest_swap()
        .times(1)
        .withf(move |sig, _| *sig == commitment)
        .returning(|_, _| {
            Ok(ProtestResult {
                status: wire_common::ProtestStatus::Resolved,
                result: Some((Amount::from(10), vec![])),
            })
        });
    let wlt = wallet(ctx).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (CurrencyUnit::Sat, maintenance_test_slot(sat)),
            (CurrencyUnit::Eur, maintenance_test_slot(eur)),
        ]),
    );
    let result = wlt.read().await.protest_swap(commitment).await.unwrap();
    assert!(matches!(
        result.status,
        wire_common::ProtestStatus::Resolved
    ));
    assert_eq!(result.result.unwrap().0, Amount::from(10));
}

pub(crate) fn contact_payment(
    amount: u64,
    mint: &url::Url,
) -> bcr_wallet_transport::NostrWalletEvent {
    let denominations: Vec<Amount> = (0..u64::BITS)
        .map(|bit| amount & (1 << bit))
        .filter(|denomination| *denomination != 0)
        .map(Amount::from)
        .collect();
    let (_info, _keyset, proofs) = test_keyset_and_proofs(&denominations);
    bcr_wallet_transport::NostrWalletEvent::ContactPayment {
        sender: node_id(NODE_ID_1).npub(),
        payload: ContactPaymentPayload {
            payment_request_id: None,
            sender: node_id(NODE_ID_1),
            proofs,
            unit: CurrencyUnit::Sat,
            memo: None,
            created_at: 123,
            mint: to_mint_url(mint),
        },
        event_id: EventId::from_byte_array([amount as u8; 32]),
    }
}

fn receiving_pocket(
    received: tokio::sync::mpsc::UnboundedSender<Amount>,
    balance: Arc<std::sync::atomic::AtomicU64>,
) -> MockUnitPocket {
    let mut pocket = MockUnitPocket::new();
    let held = balance.clone();
    pocket
        .expect_receive_proofs()
        .returning(move |_, _, proofs, _| {
            let amount = proofs.total_amount().unwrap();
            held.fetch_add(u64::from(amount), std::sync::atomic::Ordering::SeqCst);
            received.send(amount).unwrap();
            Ok((amount, vec![], None))
        });
    pocket.expect_balance().returning(move |_| {
        Ok(crate::pocket::PocketBalance {
            debit: Amount::from(balance.load(std::sync::atomic::Ordering::SeqCst)),
            credit: Amount::ZERO,
        })
    });
    pocket.expect_prepare_send().returning(|amount, _| {
        Ok(bcr_wallet_core::types::SendSummary {
            amount,
            unit: CurrencyUnit::Sat,
            ..bcr_wallet_core::types::SendSummary::new()
        })
    });
    pocket.expect_delete().returning(|| Ok(()));
    pocket
}

pub(crate) struct ExchangeGate {
    entered: tokio::sync::oneshot::Receiver<()>,
    release: tokio::sync::oneshot::Sender<()>,
    substitute_down: Arc<std::sync::atomic::AtomicBool>,
}

impl ExchangeGate {
    pub(crate) async fn entered(&mut self) {
        tokio::time::timeout(Duration::from_secs(5), &mut self.entered)
            .await
            .expect("the migration enters its exchange")
            .expect("the journal is alive");
    }

    pub(crate) fn release(self) {
        let _ = self.release.send(());
    }

    pub(crate) fn fail(self) {
        self.substitute_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.release();
    }
}

type Gate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

struct GatedJournal {
    journal: Arc<bcr_wallet_persistence::redb::pocket::PocketDB>,
    on_load: std::sync::Mutex<Option<Gate>>,
    after_put: std::sync::Mutex<Option<Gate>>,
    before_swapped: std::sync::Mutex<Option<Gate>>,
}

impl GatedJournal {
    fn new(journal: Arc<bcr_wallet_persistence::redb::pocket::PocketDB>) -> Arc<Self> {
        Arc::new(Self {
            journal,
            on_load: Default::default(),
            after_put: Default::default(),
            before_swapped: Default::default(),
        })
    }
}

async fn hold(gate: &std::sync::Mutex<Option<Gate>>) {
    let gate = gate.lock().unwrap().take();
    if let Some((entered, release)) = gate {
        let _ = entered.send(());
        let _ = release.await;
    }
}

fn pause(gate: &std::sync::Mutex<Option<Gate>>) -> JournalPause {
    let (entered_tx, entered) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    *gate.lock().unwrap() = Some((entered_tx, release_rx));
    JournalPause { entered, release }
}

#[async_trait::async_trait]
impl MigrationJournalRepository for GatedJournal {
    async fn put(
        &self,
        header: MigrationJournalHeader,
        entries: Vec<(cashu::PublicKey, cashu::SecretKey)>,
    ) -> bcr_wallet_persistence::error::Result<()> {
        self.journal.put(header, entries).await?;
        hold(&self.after_put).await;
        Ok(())
    }

    async fn update(
        &self,
        ys: Vec<cashu::PublicKey>,
        state: MigrationJournalState,
    ) -> bcr_wallet_persistence::error::Result<()> {
        if state == MigrationJournalState::Swapped {
            hold(&self.before_swapped).await;
        }
        self.journal.update(ys, state).await
    }

    async fn load(
        &self,
    ) -> bcr_wallet_persistence::error::Result<HashMap<cashu::PublicKey, MigrationJournalEntry>>
    {
        let loaded = self.journal.load().await;
        hold(&self.on_load).await;
        loaded
    }

    async fn rehead(
        &self,
        old: MigrationJournalHeader,
        new: MigrationJournalHeader,
    ) -> bcr_wallet_persistence::error::Result<()> {
        self.journal.rehead(old, new).await
    }

    async fn prune_swapped(&self) -> bcr_wallet_persistence::error::Result<()> {
        self.journal.prune_swapped().await
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RepoWrite {
    Store(String),
    Delete,
}

pub(crate) struct SwapFixture {
    pub(crate) purse: Arc<crate::purse::Purse<Wallet>>,
    pub(crate) old: Arc<RwLock<Wallet>>,
    pub(crate) channel: NostrEventChannel,
    pub(crate) rabid_url: url::Url,
    pub(crate) substitute_url: url::Url,
    consumer_starts: Arc<std::sync::atomic::AtomicUsize>,
    stored: Arc<std::sync::Mutex<Vec<WalletConfig>>>,
    repo_writes: Arc<std::sync::Mutex<Vec<RepoWrite>>>,
    txs: Arc<std::sync::Mutex<Vec<Transaction>>>,
    journal: Arc<GatedJournal>,
    substitute_down: Arc<std::sync::atomic::AtomicBool>,
    token_keyset: bcr_common::ecash::MintKeySet,
    pub(crate) old_received: tokio::sync::mpsc::UnboundedReceiver<Amount>,
    pub(crate) new_received: tokio::sync::mpsc::UnboundedReceiver<Amount>,
}

impl SwapFixture {
    pub(crate) async fn new() -> Self {
        let rabid_url = url::Url::from_str("https://rabid.example").unwrap();
        let substitute_url = url::Url::from_str("https://substitute.example").unwrap();
        let mut ctx = wallet_ctx();
        let channel = ctx.nostr_event_channel.clone();
        ctx.client.expect_mint_url().return_const(rabid_url.clone());
        ctx.client
            .expect_get_mint_keysets()
            .returning(|| Ok(vec![]));
        let consumer_starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let starts = consumer_starts.clone();
        ctx.nostr_consumer.expect_start().returning(move || {
            starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut consumer = tokio::task::JoinSet::new();
            consumer.spawn(std::future::pending());
            Ok(consumer)
        });
        ctx.nostr_transport
            .expect_has_connected_relays()
            .return_const(true);
        ctx.nostr_transport.expect_relays().return_const(vec![]);
        ctx.nostr_transport.expect_shutdown().return_const(());
        let txs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stored_txs = txs.clone();
        ctx.tx_repo.expect_store_tx().returning(move |tx| {
            let id = tx.id;
            stored_txs.lock().unwrap().push(tx);
            Ok((id, true))
        });
        ctx.tx_repo.expect_list_txs().returning(|| Ok(vec![]));
        ctx.tx_repo.expect_load_tx().returning(|id| {
            Err(bcr_wallet_persistence::error::Error::TransactionNotFound(
                id,
            ))
        });
        ctx.tx_repo.expect_delete_repo().returning(|| Ok(()));
        ctx.nostr_repo.expect_delete_repo().returning(|| Ok(()));
        ctx.contact_repo.expect_delete_repo().returning(|| Ok(()));
        ctx.payment_request_repo
            .expect_delete_repo()
            .returning(|| Ok(()));
        ctx.payment_request_repo
            .expect_get_payment_request()
            .returning(|id| {
                Ok(Some(payment_request_with(
                    id,
                    PaymentRequestDirection::Incoming,
                    PaymentRequestState::Pending,
                )))
            });
        let balance = Arc::new(std::sync::atomic::AtomicU64::new(100));
        let (old_tx, old_received) = tokio::sync::mpsc::unbounded_channel();
        let (new_tx, new_received) = tokio::sync::mpsc::unbounded_channel();
        ctx.pocket = receiving_pocket(old_tx, balance.clone());
        ctx.pocket
            .expect_retain_migratable_proofs()
            .returning(|_| Ok(vec![]));
        ctx.pocket
            .expect_with_beta_provider()
            .return_once(move |_| Box::new(receiving_pocket(new_tx, balance)));

        let (token_info, token_keyset) = core_tests::generate_random_ecash_keyset();
        let token_info = ecash::KeySetInfo::from(token_info);
        let substitute_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let down = substitute_down.clone();
        let mut substitute = MockClowderMintConnector::new();
        substitute
            .expect_mint_url()
            .return_const(substitute_url.clone());
        substitute.expect_get_clowder_id().returning(move || {
            if down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(bcr_common::client::mint::Error::Internal(
                    "substitute is down".to_string(),
                ));
            }
            Ok(test_other_pub_key())
        });
        substitute.expect_get_alpha_offline().returning(|_| {
            Ok(wire_clowder::OfflineResponse {
                offline: true,
                evidence_digest: Some([7u8; 32]),
            })
        });
        substitute
            .expect_get_mint_keysets()
            .returning(move || Ok(vec![token_info.clone()]));
        substitute.expect_get_clowder_betas().returning(move || {
            Ok(vec![ClowderBeta {
                url: url::Url::from_str("https://sub-beta.example").unwrap(),
                clowder_id: test_pub_key(),
            }])
        });
        let substitute: Arc<dyn ClowderMintConnector> = Arc::new(substitute);
        let mut beta = MockClowderMintConnector::new();
        beta.expect_get_alpha_status().returning(|_| {
            Ok(wire_clowder::AlphaStateResponse {
                state: wire_clowder::SimpleAlphaState::Rabid("rabid".to_string()),
            })
        });
        let sub_url = substitute_url.clone();
        beta.expect_get_alpha_substitute().returning(move |_| {
            Ok(wire_clowder::ConnectedMintResponse {
                mint: sub_url.clone(),
                clowder: url::Url::from_str("https://clowder.example").unwrap(),
                node_id: test_other_pub_key(),
            })
        });

        let old = wallet_with_betas(
            wallet(ctx).await,
            vec![(
                test_beta(&url::Url::from_str("https://beta.example").unwrap(), 1),
                Arc::new(beta),
            )],
        )
        .await;
        let journal = GatedJournal::new(Arc::new(
            bcr_wallet_persistence::test_utils::tests::in_memory_pocket_db(
                "w-1",
                CurrencyUnit::Sat,
            ),
        ));
        {
            let mut w = old.write().await;
            w.pockets.default_slot_mut().journal = journal.clone();
            w.client_factory = Arc::new(move |_| substitute.clone());
        }

        let stored = Arc::new(std::sync::Mutex::new(Vec::new()));
        let repo_writes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut repo = bcr_wallet_persistence::MockPurseRepository::new();
        let (st, writes) = (stored.clone(), repo_writes.clone());
        repo.expect_store().returning(move |cfg| {
            writes
                .lock()
                .unwrap()
                .push(RepoWrite::Store(cfg.name.clone()));
            st.lock().unwrap().push(cfg);
            Ok(())
        });
        let writes = repo_writes.clone();
        repo.expect_delete().returning(move |_| {
            writes.lock().unwrap().push(RepoWrite::Delete);
            Ok(())
        });
        let purse = Arc::new(crate::purse::Purse {
            repo: Box::new(repo),
            contact_repos: HashMap::from([(
                bitcoin::Network::Testnet,
                Arc::new(MockContactStoreApi::new()) as Arc<dyn ContactStoreApi>,
            )]),
            wallets: Arc::new(RwLock::new(HashMap::from([(
                "w-1".to_owned(),
                old.clone(),
            )]))),
            swap_guards: Default::default(),
            events: Default::default(),
        });
        old.read().await.start_nostr_listener(None).await;
        Self {
            purse,
            old,
            channel,
            rabid_url,
            substitute_url,
            consumer_starts,
            stored,
            repo_writes,
            txs,
            journal,
            substitute_down,
            token_keyset,
            old_received,
            new_received,
        }
    }

    pub(crate) fn consumer_starts(&self) -> usize {
        self.consumer_starts
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn gate_exchange(&self) -> ExchangeGate {
        let JournalPause { entered, release } = pause(&self.journal.on_load);
        ExchangeGate {
            entered,
            release,
            substitute_down: self.substitute_down.clone(),
        }
    }

    pub(crate) fn substitute_token(&self, amount: u64) -> Token {
        let proofs =
            core_tests::generate_random_ecash_proofs(&self.token_keyset, &[Amount::from(amount)]);
        Token::new_bitcr(
            to_mint_url(&self.substitute_url),
            proofs.into_iter().map(|p| p.try_into().unwrap()).collect(),
            None,
            CurrencyUnit::Sat,
        )
    }

    pub(crate) fn stored(&self) -> Vec<WalletConfig> {
        self.stored.lock().unwrap().clone()
    }

    pub(crate) fn repo_writes(&self) -> Vec<RepoWrite> {
        self.repo_writes.lock().unwrap().clone()
    }

    pub(crate) fn txs(&self) -> Vec<Transaction> {
        self.txs.lock().unwrap().clone()
    }
}

pub(crate) async fn next_received(
    received: &mut tokio::sync::mpsc::UnboundedReceiver<Amount>,
) -> Amount {
    tokio::time::timeout(Duration::from_secs(5), received.recv())
        .await
        .expect("the payment is received")
        .expect("the pocket is alive")
}

pub(crate) async fn settle() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

pub(crate) struct JournalPause {
    pub(crate) entered: tokio::sync::oneshot::Receiver<()>,
    pub(crate) release: tokio::sync::oneshot::Sender<()>,
}

pub(crate) struct RealProofs {
    pub(crate) purse: Arc<crate::purse::Purse<Wallet>>,
    journal: Arc<GatedJournal>,
}

impl RealProofs {
    pub(crate) async fn new() -> Self {
        let pdb = Arc::new(
            bcr_wallet_persistence::test_utils::tests::in_memory_pocket_db(
                "w-1",
                CurrencyUnit::Sat,
            ),
        );
        let (alpha_info, alpha_keyset) = core_tests::generate_random_ecash_keyset();
        let alpha_infos = test_kinfos(alpha_info);
        let mut alpha_proofs = core_tests::generate_random_ecash_proofs(
            &alpha_keyset,
            &[Amount::from(64), Amount::from(32), Amount::from(4)],
        );
        add_test_dleqs(&mut alpha_proofs);
        let (beta_info, beta_keyset) = core_tests::generate_random_ecash_keyset();
        let beta_info: ecash::KeySetInfo = beta_info.into();
        let mut beta_proofs = HashMap::new();
        for alpha in &alpha_proofs {
            pdb.store_new(alpha.clone()).await.unwrap();
            let beta =
                core_tests::generate_random_ecash_proofs(&beta_keyset, &[alpha.amount]).remove(0);
            beta_proofs.insert(Sha256::hash(&alpha.secret.to_bytes()), beta);
        }
        let substitute_url = url::Url::from_str("https://substitute.example").unwrap();

        let mut substitute = MockClowderMintConnector::new();
        substitute
            .expect_mint_url()
            .return_const(substitute_url.clone());
        substitute
            .expect_get_clowder_id()
            .returning(|| Ok(test_other_pub_key()));
        substitute.expect_get_alpha_offline().returning(|_| {
            Ok(wire_clowder::OfflineResponse {
                offline: true,
                evidence_digest: Some([7u8; 32]),
            })
        });
        substitute.expect_post_offline_exchange().returning(
            move |_fingerprints, hashes, wallet_pk, _signature, issuer| {
                let Some(beta) = beta_proofs.get(&hashes[0]) else {
                    return Err(bcr_common::client::mint::Error::InvalidRequest(
                        bcr_common::client::mint::BRError::Unknown,
                    ));
                };
                Ok(exchange_locked_for(
                    vec![beta.clone()],
                    &[hashes[0]],
                    wallet_pk,
                    issuer,
                    3600,
                ))
            },
        );
        substitute.expect_get_clowder_betas().returning(|| {
            Ok(vec![ClowderBeta {
                url: url::Url::from_str("https://substitute-beta.example").unwrap(),
                clowder_id: test_pub_key(),
            }])
        });
        substitute
            .expect_get_mint_keysets()
            .returning(move || Ok(vec![beta_info.clone()]));
        let keyset = beta_keyset.clone();
        substitute
            .expect_get_mint_keyset()
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&keyset, None)));
        substitute
            .expect_post_swap_commitment()
            .returning(|inputs, outputs, _, _, _| {
                Ok(crate::external::mint::SwapCommitmentResult {
                    inputs_ys: inputs.iter().map(|p| p.y().unwrap()).collect(),
                    outputs,
                    ..mock_commitment_result()
                })
            });
        substitute
            .expect_post_swap_committed()
            .returning(move |_, outputs, _| {
                let amounts = outputs.iter().map(|b| b.amount).collect::<Vec<_>>();
                Ok(core_tests::generate_ecash_signatures(
                    &beta_keyset,
                    &amounts,
                ))
            });
        setup_attestation_mock(&mut substitute);
        let substitute: Arc<dyn ClowderMintConnector> = Arc::new(substitute);

        let mut ctx = wallet_ctx();
        ctx.tx_repo.expect_list_txs().returning(|| Ok(vec![]));
        ctx.tx_repo.expect_load_tx().returning(|id| {
            Err(bcr_wallet_persistence::error::Error::TransactionNotFound(
                id,
            ))
        });
        ctx.client
            .expect_mint_url()
            .return_const(url::Url::from_str("https://rabid.example").unwrap());
        ctx.client
            .expect_get_mint_keysets()
            .returning(move || Ok(alpha_infos.values().cloned().collect()));
        ctx.nostr_transport.expect_relays().return_const(vec![]);
        ctx.nostr_consumer.expect_start().returning(|| {
            let mut consumer = tokio::task::JoinSet::new();
            consumer.spawn(std::future::pending());
            Ok(consumer)
        });
        let pocket = crate::pocket::unit::Pocket::new(
            CurrencyUnit::Sat,
            pdb.clone(),
            Arc::new(bcr_wallet_persistence::MockMintMeltRepository::new()),
            bip39::Mnemonic::generate(bip39::WordCount::Words12)
                .unwrap()
                .to_seed(""),
            Arc::new(crate::pocket::test_utils::tests::test_beta_provider()),
        );
        let wlt = wallet_with_pocket(ctx, Box::new(pocket)).await;
        let mut beta = MockClowderMintConnector::new();
        beta.expect_get_alpha_status().returning(|_| {
            Ok(wire_clowder::AlphaStateResponse {
                state: wire_clowder::SimpleAlphaState::Rabid("rabid".to_string()),
            })
        });
        let sub_url = substitute_url.clone();
        beta.expect_get_alpha_substitute().returning(move |_| {
            Ok(wire_clowder::ConnectedMintResponse {
                mint: sub_url.clone(),
                clowder: url::Url::from_str("https://clowder.example").unwrap(),
                node_id: test_other_pub_key(),
            })
        });
        let wlt = wallet_with_betas(
            wlt,
            vec![(
                test_beta(&url::Url::from_str("https://beta.example").unwrap(), 1),
                Arc::new(beta),
            )],
        )
        .await;
        let journal = GatedJournal::new(pdb);
        {
            let mut w = wlt.write().await;
            w.pockets.default_slot_mut().journal = journal.clone();
            w.client_factory = Arc::new(move |_| substitute.clone());
        }
        let mut repo = bcr_wallet_persistence::MockPurseRepository::new();
        repo.expect_store().returning(|_| Ok(()));
        let purse = Arc::new(crate::purse::Purse {
            repo: Box::new(repo),
            contact_repos: HashMap::new(),
            wallets: Arc::new(RwLock::new(HashMap::from([("w-1".to_owned(), wlt)]))),
            swap_guards: Default::default(),
            events: Default::default(),
        });
        Self { purse, journal }
    }

    pub(crate) fn pause_after_proofs_are_journaled(&self) -> JournalPause {
        pause(&self.journal.after_put)
    }

    pub(crate) fn pause_before_proofs_are_marked_swapped(&self) -> JournalPause {
        pause(&self.journal.before_swapped)
    }
}

fn unreachable_mint() -> bcr_common::client::mint::Error {
    bcr_common::client::mint::Error::Internal("unreachable".to_owned())
}

fn beta_without_id(url: &url::Url) -> WalletBeta {
    WalletBeta {
        url: url.clone(),
        clowder_id: None,
    }
}

fn factory_answering(answers: Vec<(url::Url, Option<secp256k1::PublicKey>)>) -> Box<ClientFactory> {
    Box::new(move |url| {
        let answer = answers
            .iter()
            .find(|(u, _)| *u == url)
            .and_then(|(_, id)| *id);
        let mut client = MockClowderMintConnector::new();
        client
            .expect_get_clowder_id()
            .returning(move || answer.ok_or_else(unreachable_mint));
        Arc::new(client)
    })
}

#[tokio::test]
async fn token_without_mint_url_resolves_stored_beta_by_node_id() {
    let mut ctx = wallet_ctx();
    ctx.client.expect_get_clowder_betas().times(0);
    let beta_url = url::Url::from_str("https://beta-a.example").unwrap();
    let wlt = wallet(ctx).await;
    let wlt = wallet_with_betas(
        wlt,
        vec![(
            test_beta(&beta_url, 3),
            Arc::new(MockClowderMintConnector::new()),
        )],
    )
    .await;

    let url = wlt
        .read()
        .await
        .beta_url(&NodeId::new(beta_id(3), bitcoin::Network::Testnet))
        .await
        .unwrap();

    assert_eq!(url, beta_url);
}

#[tokio::test]
async fn identify_betas_lists_each_node_and_url_once() {
    let url = |s: &str| url::Url::from_str(s).unwrap();
    let (holder, answering, silent) = (
        url("https://a.example"),
        url("https://b.example"),
        url("https://c.example"),
    );
    let (impostor, twin, alpha) = (
        url("https://d.example"),
        url("https://e.example"),
        url("https://f.example"),
    );
    let factory = factory_answering(vec![
        (holder.clone(), Some(beta_id(8))),
        (answering.clone(), Some(beta_id(7))),
        (silent.clone(), None),
        (impostor.clone(), Some(beta_id(1))),
        (twin.clone(), Some(beta_id(7))),
        (alpha.clone(), Some(test_pub_key())),
    ]);

    let betas = util::identify_betas(
        test_pub_key(),
        vec![
            test_beta(&holder, 1),
            beta_without_id(&holder),
            beta_without_id(&answering),
            beta_without_id(&silent),
            beta_without_id(&silent),
            beta_without_id(&impostor),
            beta_without_id(&twin),
            beta_without_id(&alpha),
        ],
        factory.as_ref(),
    )
    .await;

    assert_eq!(
        betas,
        vec![
            test_beta(&holder, 1),
            test_beta(&answering, 7),
            beta_without_id(&silent),
        ]
    );
}

fn drain_events(
    rx: &mut tokio::sync::broadcast::Receiver<crate::WalletEvent>,
) -> Vec<crate::WalletEventKind> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .map(|e| e.kind)
        .collect()
}

fn events_receive_ctx() -> MockWalletCtx {
    let mut ctx = wallet_ctx();
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://mint.example").unwrap());
    ctx.pocket
        .expect_receive_proofs()
        .returning(|_, _, _, _| Ok((Amount::ZERO, vec![test_cashu_pubkey(10)], None)));
    ctx
}

async fn events_receive(wlt: &Arc<RwLock<Wallet>>) -> Result<Uuid> {
    wlt.read()
        .await
        .receive_proofs(
            vec![],
            CurrencyUnit::Sat,
            url::Url::from_str("https://mint.example").unwrap(),
            123,
            None,
            PaymentType::Token,
            TransactionStatus::Settled,
            None,
            None,
            None,
        )
        .await
}

#[tokio::test]
async fn events_receive_emits_payment_received_and_balance_updated() {
    use crate::WalletEventKind::*;
    let mut ctx = events_receive_ctx();
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .returning(|tx| Ok((tx.id, true)));
    let mut rx = ctx.events.subscribe();
    let wlt = wallet(ctx).await;

    let tx_id = events_receive(&wlt).await.unwrap();

    assert_eq!(
        drain_events(&mut rx),
        vec![PaymentReceived(tx_id), BalanceUpdated]
    );
}

#[tokio::test]
async fn events_known_transaction_emits_no_second_payment() {
    use crate::WalletEventKind::*;
    let mut ctx = events_receive_ctx();
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .returning(|tx| Ok((tx.id, false)));
    let mut rx = ctx.events.subscribe();
    let wlt = wallet(ctx).await;

    events_receive(&wlt).await.unwrap();

    assert_eq!(drain_events(&mut rx), vec![BalanceUpdated]);
}

#[tokio::test]
async fn events_unchanged_refresh_emits_nothing_extra() {
    use crate::WalletEventKind::*;
    let mut ctx = wallet_ctx();
    ctx.journal.expect_load().returning(|| Ok(HashMap::new()));
    let tx = reclaimable_tx(Amount::from(10));
    let tx_id = tx.id;
    ctx.tx_repo
        .expect_load_tx()
        .returning(move |_| Ok(tx.clone()));
    ctx.client.expect_post_check_state().returning(|_| {
        Ok(vec![cashu::ProofState {
            y: test_cashu_pubkey(10),
            state: cashu::State::Spent,
            witness: None,
        }])
    });
    let mut previous = vec![
        Some(TransactionStatus::Pending),
        Some(TransactionStatus::Settled),
    ]
    .into_iter();
    ctx.tx_repo
        .expect_update_status()
        .returning(move |_, _| Ok(previous.next().unwrap()));
    let mut rx = ctx.events.subscribe();
    let wlt = wallet(ctx).await;

    wlt.read().await.refresh_tx(tx_id).await.unwrap();
    assert_eq!(
        drain_events(&mut rx),
        vec![TransactionUpdated(tx_id), BalanceUpdated]
    );

    wlt.read().await.refresh_tx(tx_id).await.unwrap();
    assert!(drain_events(&mut rx).is_empty());
}

#[tokio::test]
async fn events_reclaim_of_a_settled_original_still_emits_balance() {
    let mut ctx = wallet_ctx();
    ctx.journal.expect_load().returning(|| Ok(HashMap::new()));
    let tx = reclaimable_tx(Amount::from(10));
    let tx_id = tx.id;
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_post_check_state()
        .returning(|_| Ok(vec![]));
    ctx.tx_repo
        .expect_load_tx()
        .returning(move |_| Ok(tx.clone()));
    ctx.tx_repo
        .expect_store_tx()
        .returning(|t| Ok((t.id, true)));
    ctx.pocket
        .expect_reclaim_proofs()
        .returning(|_, _, _, _| Ok(Amount::from(7)));
    ctx.tx_repo
        .expect_update_status()
        .returning(|_, _| Ok(Some(TransactionStatus::Settled)));
    ctx.tx_repo.expect_link_txs().returning(|_, _, _| Ok(()));
    let mut rx = ctx.events.subscribe();
    let wlt = wallet(ctx).await;

    wlt.read().await.reclaim_tx(tx_id).await.unwrap();

    assert!(drain_events(&mut rx).contains(&crate::WalletEventKind::BalanceUpdated));
}

fn pending_tx(n: u64) -> Transaction {
    tx_with(
        n,
        n,
        10,
        TransactionDirection::Outgoing,
        PaymentType::Token,
        TransactionStatus::Pending,
    )
}

async fn refresh_txs_with(
    txs: Vec<Transaction>,
    spent: HashSet<cashu::PublicKey>,
) -> (usize, Vec<usize>, Vec<Uuid>) {
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let settled = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (calls_clone, settled_clone) = (calls.clone(), settled.clone());
    let mut ctx = wallet_ctx();
    ctx.journal.expect_load().returning(|| Ok(HashMap::new()));
    ctx.tx_repo
        .expect_list_txs()
        .returning(move || Ok(txs.clone()));
    ctx.client.expect_post_check_state().returning(move |req| {
        calls_clone.lock().unwrap().push(req.ys.len());
        Ok(req
            .ys
            .iter()
            .map(|y| cashu::ProofState {
                y: *y,
                state: if spent.contains(y) {
                    cashu::State::Spent
                } else {
                    cashu::State::Unspent
                },
                witness: None,
            })
            .collect())
    });
    ctx.tx_repo
        .expect_update_status()
        .returning(move |id, status| {
            assert_eq!(status, TransactionStatus::Settled);
            settled_clone.lock().unwrap().push(id);
            Ok(None)
        });
    let mut rx = ctx.events.subscribe();
    let wlt = wallet(ctx).await;
    let updated = wlt.read().await.refresh_txs().await.unwrap();
    assert_eq!(drain_events(&mut rx).len(), 2 * updated);
    let (calls, mut settled) = (
        calls.lock().unwrap().clone(),
        settled.lock().unwrap().clone(),
    );
    settled.sort();
    (updated, calls, settled)
}

#[tokio::test]
async fn refresh_txs_settles_spent_in_chunked_check_state() {
    let txs: Vec<_> = (0..250).map(pending_tx).collect();
    let spent_txs = [&txs[0], &txs[99], &txs[100], &txs[249]];
    let spent = spent_txs.iter().map(|tx| tx.ys[0]).collect();
    let mut expected: Vec<_> = spent_txs.iter().map(|tx| tx.id).collect();
    expected.sort();

    let (updated, calls, settled) = refresh_txs_with(txs.clone(), spent).await;
    assert_eq!(updated, 4);
    assert_eq!(calls, vec![100, 100, 50]);
    assert_eq!(settled, expected);
}

#[tokio::test]
async fn refresh_txs_settles_nothing_when_check_state_fails() {
    let txs: Vec<_> = (0..3).map(pending_tx).collect();
    let mut ctx = wallet_ctx();
    ctx.journal.expect_load().returning(|| Ok(HashMap::new()));
    ctx.tx_repo
        .expect_list_txs()
        .returning(move || Ok(txs.clone()));
    ctx.client
        .expect_post_check_state()
        .returning(|_| Err(bcr_common::client::mint::Error::Internal("down".into())));
    let wlt = wallet(ctx).await;
    assert_eq!(wlt.read().await.refresh_txs().await.unwrap(), 0);
}

#[tokio::test]
async fn refresh_txs_ignores_states_of_proofs_outside_the_checked_chunk() {
    let txs: Vec<_> = (0..150).map(pending_tx).collect();
    let all: Vec<_> = txs.iter().map(|tx| tx.ys[0]).collect();
    let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut ctx = wallet_ctx();
    ctx.journal.expect_load().returning(|| Ok(HashMap::new()));
    ctx.tx_repo
        .expect_list_txs()
        .returning(move || Ok(txs.clone()));
    ctx.client.expect_post_check_state().returning(move |_| {
        if !failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Err(bcr_common::client::mint::Error::Internal("down".into()));
        }
        Ok(all
            .iter()
            .map(|y| cashu::ProofState {
                y: *y,
                state: cashu::State::Spent,
                witness: None,
            })
            .collect())
    });
    ctx.tx_repo
        .expect_update_status()
        .returning(|_, _| Ok(None));
    let wlt = wallet(ctx).await;
    assert_eq!(wlt.read().await.refresh_txs().await.unwrap(), 50);
}

#[tokio::test]
async fn refresh_txs_counts_only_the_transactions_it_settles() {
    let txs: Vec<_> = (0..2).map(pending_tx).collect();
    let spent = txs.iter().map(|tx| tx.ys[0]).collect::<Vec<_>>();
    let first = txs[0].id;
    let mut ctx = wallet_ctx();
    ctx.journal.expect_load().returning(|| Ok(HashMap::new()));
    ctx.tx_repo
        .expect_list_txs()
        .returning(move || Ok(txs.clone()));
    ctx.client.expect_post_check_state().returning(move |_| {
        Ok(spent
            .iter()
            .map(|y| cashu::ProofState {
                y: *y,
                state: cashu::State::Spent,
                witness: None,
            })
            .collect())
    });
    ctx.tx_repo
        .expect_update_status()
        .returning(move |id, _| Ok((id == first).then_some(TransactionStatus::Settled)));
    let wlt = wallet(ctx).await;
    assert_eq!(wlt.read().await.refresh_txs().await.unwrap(), 1);
}

fn gift_wrap() -> nostr::event::Event {
    use nostr::event::FinalizeEvent;
    nostr::event::EventBuilder::new(nostr::event::Kind::GiftWrap, "")
        .finalize(&nostr::key::Keys::generate())
        .unwrap()
}

fn request_event_with_id(id: Uuid, event: EventId) -> bcr_wallet_transport::NostrWalletEvent {
    let mut request = contact_payment_request_event(id, node_id(NODE_ID_1).npub());
    if let bcr_wallet_transport::NostrWalletEvent::ContactPaymentRequest { event_id, .. } =
        &mut request
    {
        *event_id = event;
    }
    request
}

fn expect_decoded_requests(ctx: &mut MockWalletCtx, requests: Vec<(EventId, Uuid)>) {
    ctx.nostr_transport
        .expect_decode_gift_wrap()
        .returning(move |event| {
            Ok(requests
                .iter()
                .find(|(id, _)| *id == event.id)
                .map(|(id, request)| request_event_with_id(*request, *id)))
        });
}

fn request_ids(report: &crate::SyncReport) -> Vec<Uuid> {
    report.payment_requests.iter().map(|(_, id)| *id).collect()
}

fn expect_claims_once_per_event(ctx: &mut MockWalletCtx) {
    let done = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    ctx.nostr_repo
        .expect_claim_push_event()
        .returning(move |id| {
            Ok(if done.lock().unwrap().insert(id.to_owned()) {
                PushClaimState::Claimed(Uuid::new_v4())
            } else {
                PushClaimState::Done
            })
        });
}

fn expect_push_fetches(
    ctx: &mut MockWalletCtx,
    named: Vec<nostr::event::Event>,
    missed: Vec<nostr::event::Event>,
) {
    ctx.nostr_repo
        .expect_record_push_receipt()
        .returning(|_| Ok(()));
    ctx.nostr_repo
        .expect_current_offset()
        .returning(|| Ok(nostr::types::Timestamp::zero()));
    ctx.nostr_transport
        .expect_fetch_gift_wraps()
        .returning(move |_| Ok(named.clone()));
    ctx.nostr_transport
        .expect_fetch_gift_wraps_since()
        .returning(move |_| Ok(missed.clone()));
}

#[tokio::test]
async fn handle_push_duplicate_reclaims_once() {
    let mut ctx = wallet_ctx();
    let id = Uuid::new_v4();
    let pushed = gift_wrap();
    let time = pushed.created_at;
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(|| Ok(vec![]));
    expect_push_fetches(&mut ctx, vec![pushed.clone()], vec![pushed.clone()]);
    expect_claims_once_per_event(&mut ctx);
    expect_decoded_requests(&mut ctx, vec![(pushed.id, id)]);
    ctx.nostr_repo
        .expect_complete_push_claim()
        .withf(move |_, at| *at == Some(time))
        .times(1)
        .returning(|_, _| Ok(()));
    let mut stored = record_stored_payment_requests(&mut ctx);
    let wlt = wallet(ctx).await;

    wlt.read().await.handle_push(pushed.id).await.unwrap();
    wlt.read().await.handle_push(pushed.id).await.unwrap();

    assert_eq!(stored.try_recv().unwrap(), id);
    assert!(stored.try_recv().is_err());
}

#[tokio::test]
async fn handle_push_reclaims_missed_events_and_due_retries() {
    let mut ctx = wallet_ctx();
    let (pushed, retried, missed) = (gift_wrap(), gift_wrap(), gift_wrap());
    let requests: Vec<_> = [&pushed, &retried, &missed]
        .map(|event| (event.id, Uuid::new_v4()))
        .to_vec();
    let due = retried.id;
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(move || Ok(vec![due.to_hex()]));
    ctx.nostr_repo
        .expect_record_push_receipt()
        .returning(|_| Ok(()));
    ctx.nostr_repo
        .expect_current_offset()
        .returning(|| Ok(nostr::types::Timestamp::from_secs(CATCH_UP_WINDOW_SECS + 5)));
    let expected = vec![retried.id, pushed.id];
    let named = vec![pushed.clone(), retried];
    ctx.nostr_transport
        .expect_fetch_gift_wraps()
        .withf(move |ids| *ids == expected)
        .times(1)
        .return_once(move |_| Ok(named));
    ctx.nostr_transport
        .expect_fetch_gift_wraps_since()
        .withf(|since| since.as_secs() == 5)
        .times(1)
        .return_once(move |_| Ok(vec![missed]));
    expect_claims_once_per_event(&mut ctx);
    expect_decoded_requests(&mut ctx, requests.clone());
    ctx.nostr_repo
        .expect_complete_push_claim()
        .times(3)
        .returning(|_, _| Ok(()));
    let mut stored = record_stored_payment_requests(&mut ctx);
    let wlt = wallet(ctx).await;

    let report = wlt.read().await.handle_push(pushed.id).await.unwrap();

    let mut reported = report.payment_requests;
    let mut expected = requests.clone();
    reported.sort();
    expected.sort();
    assert_eq!(reported, expected);
    for (_, request) in requests {
        assert_eq!(stored.try_recv().unwrap(), request);
    }
}

#[tokio::test]
async fn handle_push_releases_the_claim_of_its_owner_when_reclaim_fails() {
    let mut ctx = wallet_ctx();
    let pushed = gift_wrap();
    let owner = Uuid::new_v4();
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(|| Ok(vec![]));
    expect_push_fetches(&mut ctx, vec![pushed.clone()], vec![]);
    ctx.nostr_repo
        .expect_claim_push_event()
        .returning(move |_| Ok(PushClaimState::Claimed(owner)));
    expect_decoded_requests(&mut ctx, vec![(pushed.id, Uuid::new_v4())]);
    ctx.nostr_repo
        .expect_release_push_claim()
        .withf(move |_, released| *released == owner)
        .times(1)
        .returning(|_, _| Ok(()));
    ctx.nostr_repo.expect_complete_push_claim().never();
    ctx.payment_request_repo
        .expect_add_payment_request()
        .returning(|_| {
            Err(bcr_wallet_persistence::error::Error::BorshSerialization(
                "store failed".into(),
            ))
        });
    let wlt = wallet(ctx).await;

    wlt.read().await.handle_push(pushed.id).await.unwrap();
}

#[test]
fn catch_up_since_covers_the_window_before_now() {
    let now = nostr::types::Timestamp::now().as_secs();
    let future = nostr::types::Timestamp::from_secs(now + 30 * 24 * 60 * 60);
    assert!(catch_up_since(future).as_secs() <= now - CATCH_UP_WINDOW_SECS);
    assert_eq!(
        catch_up_since(nostr::types::Timestamp::from_secs(CATCH_UP_WINDOW_SECS + 5)).as_secs(),
        5
    );
}

#[test]
fn catch_up_since_reaches_a_gift_wrap_dated_two_days_before_the_offset() {
    let offset = nostr::types::Timestamp::now();
    let nip59_randomization = 2 * 24 * 60 * 60;
    assert!(catch_up_since(offset).as_secs() <= offset.as_secs() - nip59_randomization);
}

#[tokio::test]
async fn handle_push_completes_a_gift_wrap_it_cannot_decode() {
    let mut ctx = wallet_ctx();
    let pushed = gift_wrap();
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(|| Ok(vec![]));
    expect_push_fetches(&mut ctx, vec![pushed.clone()], vec![]);
    expect_claims_once_per_event(&mut ctx);
    ctx.nostr_transport
        .expect_decode_gift_wrap()
        .returning(|_| Err(TransportError::Network("not for this key".into())));
    ctx.nostr_repo
        .expect_complete_push_claim()
        .withf(|_, time| time.is_none())
        .times(1)
        .returning(|_, _| Ok(()));
    ctx.nostr_repo.expect_release_push_claim().never();
    let wlt = wallet(ctx).await;

    wlt.read().await.handle_push(pushed.id).await.unwrap();
}

#[tokio::test]
async fn handle_push_fails_unless_the_pushed_event_is_found_or_already_reclaimed() {
    for (completed, expect_ok) in [(false, false), (true, true)] {
        let mut ctx = wallet_ctx();
        let missed = gift_wrap();
        let request = Uuid::new_v4();
        ctx.nostr_repo
            .expect_due_push_retries()
            .returning(|| Ok(vec![]));
        ctx.nostr_repo
            .expect_record_push_receipt()
            .returning(|_| Ok(()));
        ctx.nostr_repo
            .expect_current_offset()
            .returning(|| Ok(nostr::types::Timestamp::zero()));
        ctx.nostr_transport
            .expect_fetch_gift_wraps()
            .returning(|_| Err(TransportError::Network("relay down".into())));
        let caught_up = vec![missed.clone()];
        ctx.nostr_transport
            .expect_fetch_gift_wraps_since()
            .returning(move |_| Ok(caught_up.clone()));
        expect_claims_once_per_event(&mut ctx);
        expect_decoded_requests(&mut ctx, vec![(missed.id, request)]);
        ctx.nostr_repo
            .expect_complete_push_claim()
            .times(1)
            .returning(|_, _| Ok(()));
        ctx.nostr_repo.expect_push_claim().returning(move |id| {
            Ok(Some(bcr_wallet_persistence::PushClaim {
                event_id: id.to_owned(),
                completed_at: completed.then(nostr::types::Timestamp::now),
                ..Default::default()
            }))
        });
        let mut stored = record_stored_payment_requests(&mut ctx);
        let wlt = wallet(ctx).await;

        let pushed = EventId::from_byte_array([4u8; 32]);
        let result = wlt.read().await.handle_push(pushed).await;

        assert_eq!(result.is_ok(), expect_ok);
        if !expect_ok {
            assert!(matches!(result, Err(Error::PushedEventNotFound(id)) if id == pushed));
        }
        assert_eq!(stored.try_recv().unwrap(), request);
    }
}

#[tokio::test]
async fn handle_push_reclaims_the_pushed_event_when_catch_up_fails() {
    let mut ctx = wallet_ctx();
    let id = Uuid::new_v4();
    let pushed = gift_wrap();
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(|| Ok(vec![]));
    ctx.nostr_repo
        .expect_record_push_receipt()
        .returning(|_| Ok(()));
    ctx.nostr_repo
        .expect_current_offset()
        .returning(|| Ok(nostr::types::Timestamp::zero()));
    let named = vec![pushed.clone()];
    ctx.nostr_transport
        .expect_fetch_gift_wraps()
        .returning(move |_| Ok(named.clone()));
    ctx.nostr_transport
        .expect_fetch_gift_wraps_since()
        .returning(|_| Err(TransportError::Network("relay down".into())));
    expect_decoded_requests(&mut ctx, vec![(pushed.id, id)]);
    let mut stored = record_stored_payment_requests(&mut ctx);
    let wlt = wallet(ctx).await;

    let report = wlt.read().await.handle_push(pushed.id).await.unwrap();

    assert_eq!(report.payment_requests, vec![(pushed.id, id)]);
    assert_eq!(report.failed_wallets.len(), 1);
    assert_eq!(stored.try_recv().unwrap(), id);
}

#[tokio::test]
async fn handle_push_completes_a_payment_request_that_is_already_stored() {
    let mut ctx = wallet_ctx();
    let pushed = gift_wrap();
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(|| Ok(vec![]));
    expect_push_fetches(&mut ctx, vec![pushed.clone()], vec![]);
    expect_decoded_requests(&mut ctx, vec![(pushed.id, Uuid::new_v4())]);
    ctx.nostr_repo
        .expect_claim_push_event()
        .returning(|_| Ok(PushClaimState::Claimed(Uuid::new_v4())));
    ctx.nostr_repo
        .expect_complete_push_claim()
        .times(1)
        .returning(|_, _| Ok(()));
    ctx.nostr_repo.expect_release_push_claim().never();
    ctx.payment_request_repo
        .expect_add_payment_request()
        .returning(|stored| {
            Err(
                bcr_wallet_persistence::error::Error::PaymentRequestAlreadyExists(
                    stored.id.to_string(),
                ),
            )
        });
    let wlt = wallet(ctx).await;

    wlt.read().await.handle_push(pushed.id).await.unwrap();
}

#[tokio::test]
async fn handle_push_backs_off_a_due_retry_no_relay_returns() {
    let mut ctx = wallet_ctx();
    let pushed = gift_wrap();
    let lost = EventId::from_byte_array([9u8; 32]);
    let owner = Uuid::new_v4();
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(move || Ok(vec![lost.to_hex()]));
    expect_push_fetches(&mut ctx, vec![pushed.clone()], vec![]);
    expect_decoded_requests(&mut ctx, vec![(pushed.id, Uuid::new_v4())]);
    ctx.nostr_repo
        .expect_claim_push_event()
        .returning(move |_| Ok(PushClaimState::Claimed(owner)));
    ctx.nostr_repo
        .expect_complete_push_claim()
        .withf(move |id, _| id == pushed.id.to_hex())
        .times(1)
        .returning(|_, _| Ok(()));
    ctx.nostr_repo
        .expect_release_push_claim()
        .withf(move |id, released| id == lost.to_hex() && *released == owner)
        .times(1)
        .returning(|_, _| Ok(()));
    let _stored = record_stored_payment_requests(&mut ctx);
    let wlt = wallet(ctx).await;

    wlt.read().await.handle_push(pushed.id).await.unwrap();
}

#[tokio::test]
async fn retry_push_reclaims_fetches_only_the_due_events() {
    let mut ctx = wallet_ctx();
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(|| Ok(vec![]));
    ctx.nostr_transport.expect_fetch_gift_wraps().never();
    let wlt = wallet(ctx).await;
    assert_eq!(wlt.read().await.retry_push_reclaims().await.unwrap(), 0);

    let mut ctx = wallet_ctx();
    let (retried, id) = (gift_wrap(), Uuid::new_v4());
    let due = retried.id;
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(move || Ok(vec![due.to_hex()]));
    let named = vec![retried.clone()];
    ctx.nostr_transport
        .expect_fetch_gift_wraps()
        .withf(move |ids| *ids == [due])
        .times(1)
        .return_once(move |_| Ok(named));
    expect_decoded_requests(&mut ctx, vec![(retried.id, id)]);
    let mut stored = record_stored_payment_requests(&mut ctx);
    let wlt = wallet(ctx).await;
    assert_eq!(wlt.read().await.retry_push_reclaims().await.unwrap(), 1);
    assert_eq!(stored.try_recv().unwrap(), id);
}

#[tokio::test]
async fn handle_push_reaches_every_wallet_of_the_recipient() {
    let pushed = gift_wrap();
    let mut wallets = HashMap::new();
    for id in ["w-1", "w-2"] {
        let mut ctx = wallet_ctx();
        ctx.nostr_repo
            .expect_due_push_retries()
            .returning(|| Ok(vec![]));
        ctx.nostr_repo
            .expect_record_push_receipt()
            .times(1)
            .returning(move |_| match id {
                "w-1" => Ok(()),
                _ => Err(bcr_wallet_persistence::error::Error::BorshSerialization(
                    "boom".into(),
                )),
            });
        ctx.nostr_repo
            .expect_current_offset()
            .returning(|| Ok(nostr::types::Timestamp::zero()));
        let named = vec![pushed.clone()];
        ctx.nostr_transport
            .expect_fetch_gift_wraps()
            .returning(move |_| Ok(named.clone()));
        ctx.nostr_transport
            .expect_fetch_gift_wraps_since()
            .returning(|_| Ok(vec![]));
        expect_decoded_requests(&mut ctx, vec![]);
        wallets.insert(id.to_owned(), wallet(ctx).await);
    }
    let node_id = wallets["w-1"].read().await.node_id();
    let recipient = node_id.npub();
    let mut repo = bcr_wallet_persistence::MockPurseRepository::new();
    repo.expect_list_ids()
        .returning(|| Ok(vec!["w-1".to_owned(), "w-2".to_owned()]));
    repo.expect_load().returning(move |id| {
        Ok(bcr_wallet_core::types::WalletConfig {
            wallet_id: id.to_owned(),
            network: node_id.network(),
            pub_key: node_id.pub_key(),
            ..crate::purse::tests::wlt_cfg()
        })
    });
    let app = crate::tests::app_state_of(Arc::new(crate::purse::Purse {
        repo: Box::new(repo),
        contact_repos: HashMap::new(),
        wallets: Arc::new(RwLock::new(wallets)),
        swap_guards: Default::default(),
        events: Default::default(),
    }));

    let report = app
        .handle_push(bcr_wallet_transport::push::PushPayload {
            event_id: pushed.id,
            recipient,
        })
        .await
        .unwrap();

    assert_eq!(report.failed_wallets, vec!["w-2".to_owned()]);
}

#[tokio::test]
async fn live_listener_and_push_reclaim_one_event_once() {
    let mut ctx = wallet_ctx();
    let nostr_event_channel = ctx.nostr_event_channel.clone();
    let id = Uuid::new_v4();
    let pushed = gift_wrap();
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(|| Ok(vec![]));
    expect_push_fetches(&mut ctx, vec![pushed.clone()], vec![]);
    expect_claims_once_per_event(&mut ctx);
    expect_decoded_requests(&mut ctx, vec![(pushed.id, id)]);
    ctx.nostr_repo
        .expect_complete_push_claim()
        .times(1)
        .returning(|_, _| Ok(()));
    ctx.nostr_consumer
        .expect_start()
        .returning(|| Ok(tokio::task::JoinSet::new()));
    let mut stored = record_stored_payment_requests(&mut ctx);
    let wlt = wallet(ctx).await;
    wlt.read().await.start_nostr_listener(None).await;

    nostr_event_channel.publish(request_event_with_id(id, pushed.id));
    wlt.read().await.handle_push(pushed.id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(stored.try_recv().unwrap(), id);
    assert!(stored.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn claim_is_renewed_while_a_slow_reclaim_runs() {
    let renewals = std::sync::atomic::AtomicUsize::new(0);
    let out = super::with_renewal(
        Duration::from_secs(30),
        || async {
            renewals.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        },
        async {
            tokio::time::sleep(Duration::from_secs(100)).await;
            7
        },
    )
    .await;

    assert_eq!(out, 7);
    assert_eq!(renewals.load(std::sync::atomic::Ordering::SeqCst), 3);
}

struct StallCatchUp(MockTransport);

#[async_trait::async_trait]
impl TransportApi for StallCatchUp {
    async fn send_private_msg(&self, target: String, payload: String) -> TransportResult<EventId> {
        self.0.send_private_msg(target, payload).await
    }
    async fn shutdown(&self) {
        self.0.shutdown().await
    }
    fn relays(&self) -> &[nostr::types::RelayUrl] {
        self.0.relays()
    }
    async fn has_connected_relays(&self) -> bool {
        self.0.has_connected_relays().await
    }
    async fn retry_messages(&self) -> TransportResult<usize> {
        self.0.retry_messages().await
    }
    async fn queue_retry_message(
        &self,
        recipient: Option<String>,
        payload: String,
    ) -> TransportResult<()> {
        self.0.queue_retry_message(recipient, payload).await
    }
    async fn fetch_relay_list(
        &self,
        npub: nostr::key::PublicKey,
        relays: Vec<nostr::types::RelayUrl>,
    ) -> TransportResult<Vec<nostr::types::RelayUrl>> {
        self.0.fetch_relay_list(npub, relays).await
    }
    async fn fetch_gift_wraps(
        &self,
        ids: Vec<EventId>,
    ) -> TransportResult<Vec<nostr::event::Event>> {
        self.0.fetch_gift_wraps(ids).await
    }
    async fn fetch_gift_wraps_since(
        &self,
        _since: nostr::types::Timestamp,
    ) -> TransportResult<Vec<nostr::event::Event>> {
        std::future::pending().await
    }
    async fn decode_gift_wrap(
        &self,
        event: &nostr::event::Event,
    ) -> TransportResult<Option<bcr_wallet_transport::NostrWalletEvent>> {
        self.0.decode_gift_wrap(event).await
    }
    async fn send_device_request(
        &self,
        method: bcr_wallet_transport::push::DeviceMethod,
        request: bcr_wallet_transport::push::DeviceRequest,
    ) -> TransportResult<()> {
        self.0.send_device_request(method, request).await
    }
}

async fn app_with_wallet(
    wallet: Arc<RwLock<Wallet>>,
) -> (Arc<crate::AppState>, nostr::key::PublicKey) {
    app_with_wallets(vec![wallet]).await
}

async fn app_with_wallets(
    wallets: Vec<Arc<RwLock<Wallet>>>,
) -> (Arc<crate::AppState>, nostr::key::PublicKey) {
    let node_id = wallets[0].read().await.node_id();
    let npub = node_id.npub();
    let ids: Vec<String> = (1..=wallets.len()).map(|i| format!("w-{i}")).collect();
    let listed = ids.clone();
    let mut repo = bcr_wallet_persistence::MockPurseRepository::new();
    repo.expect_list_ids().returning(move || Ok(listed.clone()));
    repo.expect_load().returning(move |id| {
        Ok(bcr_wallet_core::types::WalletConfig {
            wallet_id: id.to_owned(),
            network: node_id.network(),
            pub_key: node_id.pub_key(),
            ..crate::purse::tests::wlt_cfg()
        })
    });
    let app = crate::tests::app_state_of(Arc::new(crate::purse::Purse {
        repo: Box::new(repo),
        contact_repos: HashMap::new(),
        wallets: Arc::new(RwLock::new(ids.into_iter().zip(wallets).collect())),
        swap_guards: Default::default(),
        events: Default::default(),
    }));
    (app, npub)
}

fn deadline_in(millis: u64) -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_millis(millis)
}

struct WrapScenario {
    app: Arc<crate::AppState>,
    push: bcr_wallet_transport::push::PushPayload,
    request: Uuid,
    stored: tokio::sync::mpsc::UnboundedReceiver<Uuid>,
}

async fn wrap_scenario() -> WrapScenario {
    let mut ctx = wallet_ctx();
    let request = Uuid::new_v4();
    let pushed = gift_wrap();
    let time = pushed.created_at;
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(|| Ok(vec![]));
    expect_push_fetches(&mut ctx, vec![pushed.clone()], vec![pushed.clone()]);
    expect_claims_once_per_event(&mut ctx);
    expect_decoded_requests(&mut ctx, vec![(pushed.id, request)]);
    ctx.nostr_repo
        .expect_complete_push_claim()
        .withf(move |_, at| *at == Some(time))
        .times(1)
        .returning(|_, _| Ok(()));
    let stored = record_stored_payment_requests(&mut ctx);
    let wlt = wallet(ctx).await;
    let (app, recipient) = app_with_wallet(wlt).await;
    let push = bcr_wallet_transport::push::PushPayload {
        event_id: pushed.id,
        recipient,
    };
    WrapScenario {
        app,
        push,
        request,
        stored,
    }
}

#[tokio::test]
async fn push_and_sync_same_wrap_once() {
    let mut pushed_first = wrap_scenario().await;
    pushed_first
        .app
        .handle_push(pushed_first.push.clone())
        .await
        .unwrap();
    let report = pushed_first.app.sync_once(deadline_in(5000)).await;
    assert_eq!(report, crate::SyncReport::default());
    assert_eq!(
        pushed_first.stored.try_recv().unwrap(),
        pushed_first.request
    );
    assert!(pushed_first.stored.try_recv().is_err());

    let mut synced_first = wrap_scenario().await;
    let report = synced_first.app.sync_once(deadline_in(5000)).await;
    assert_eq!(request_ids(&report), vec![synced_first.request]);
    assert!(report.transactions.is_empty());
    synced_first
        .app
        .handle_push(synced_first.push.clone())
        .await
        .unwrap();
    assert_eq!(
        synced_first.stored.try_recv().unwrap(),
        synced_first.request
    );
    assert!(synced_first.stored.try_recv().is_err());
}

#[tokio::test]
async fn sync_failing_wallet_keeps_other_wallets_items() {
    let mut failing = wallet_ctx();
    let down = || bcr_wallet_persistence::error::Error::BorshSerialization("boom".into());
    failing
        .nostr_repo
        .expect_due_push_retries()
        .returning(move || Err(down()));
    failing
        .nostr_repo
        .expect_current_offset()
        .returning(move || Err(down()));
    let (healthy, mut stored) = one_event_wallet().await;
    let (app, _) = app_with_wallets(vec![wallet(failing).await, healthy]).await;

    let report = app.sync_once(deadline_in(5000)).await;

    assert_eq!(request_ids(&report), vec![stored.try_recv().unwrap()]);
    assert!(!report.timed_out);
    assert_eq!(report.failed_wallets, vec!["w-1".to_owned()]);
}

#[tokio::test(start_paused = true)]
async fn sync_reaches_the_wallet_behind_a_stalled_one() {
    let mut stalled = wallet_ctx();
    stalled.stall_catch_up = true;
    stalled
        .nostr_repo
        .expect_due_push_retries()
        .returning(|| Ok(vec![]));
    stalled
        .nostr_repo
        .expect_current_offset()
        .returning(|| Ok(nostr::types::Timestamp::zero()));
    let (healthy, mut stored) = one_event_wallet().await;
    let (app, _) = app_with_wallets(vec![wallet(stalled).await, healthy]).await;

    let report = app.sync_once(deadline_in(1000)).await;

    assert_eq!(request_ids(&report), vec![stored.try_recv().unwrap()]);
    assert!(report.timed_out);
    assert!(report.failed_wallets.is_empty());
}

#[tokio::test]
async fn sync_catches_up_from_the_offset_its_retries_have_not_advanced() {
    let mut ctx = wallet_ctx();
    let retried = gift_wrap();
    let due = retried.id;
    let before =
        nostr::types::Timestamp::from_secs(retried.created_at.as_secs() - 4 * CATCH_UP_WINDOW_SECS);
    let offset = Arc::new(std::sync::Mutex::new(before));
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(move || Ok(vec![due.to_hex()]));
    ctx.nostr_transport
        .expect_fetch_gift_wraps()
        .returning(move |_| Ok(vec![retried.clone()]));
    expect_claims_once_per_event(&mut ctx);
    expect_decoded_requests(&mut ctx, vec![(due, Uuid::new_v4())]);
    let advanced = offset.clone();
    ctx.nostr_repo
        .expect_complete_push_claim()
        .returning(move |_, at| {
            *advanced.lock().unwrap() = at.unwrap();
            Ok(())
        });
    let _stored = record_stored_payment_requests(&mut ctx);
    ctx.nostr_repo
        .expect_current_offset()
        .returning(move || Ok(*offset.lock().unwrap()));
    ctx.nostr_transport
        .expect_fetch_gift_wraps_since()
        .withf(move |since| *since == catch_up_since(before))
        .times(1)
        .returning(|_| Ok(vec![]));
    let (app, _) = app_with_wallet(wallet(ctx).await).await;

    let report = app.sync_once(deadline_in(5000)).await;

    assert!(report.failed_wallets.is_empty());
}

#[tokio::test]
async fn retried_token_receive_keeps_its_transaction_id() {
    let mut ctx = wallet_ctx();
    let mint = url::Url::from_str("https://mint.example").unwrap();
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.client.expect_mint_url().return_const(mint.clone());
    let committed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = committed.clone();
    ctx.pocket
        .expect_receive_proofs()
        .times(2)
        .returning(move |_, _, _, config| {
            seen.lock().unwrap().push(config.transaction.unwrap().id);
            Ok((Amount::from(8), vec![], None))
        });
    let mut seq = mockall::Sequence::new();
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .in_sequence(&mut seq)
        .returning(|_| {
            Err(bcr_wallet_persistence::error::Error::BorshSerialization(
                "boom".into(),
            ))
        });
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .in_sequence(&mut seq)
        .returning(|tx| Ok((tx.id, true)));
    let (_info, _keyset, proofs) = test_keyset_and_proofs(&[Amount::from(8)]);
    let wlt = wallet(ctx).await;
    let receive = || async {
        wlt.read()
            .await
            .receive_proofs(
                proofs.clone(),
                CurrencyUnit::Sat,
                mint.clone(),
                0,
                None,
                PaymentType::Token,
                TransactionStatus::Settled,
                None,
                None,
                None,
            )
            .await
    };

    assert!(receive().await.is_err());
    let stored = receive().await.unwrap();

    assert_eq!(*committed.lock().unwrap(), vec![stored, stored]);
}

#[tokio::test]
async fn receive_keeps_its_swap_commitment_until_the_transaction_is_stored() {
    let mut ctx = wallet_ctx();
    let commitment = secp256k1::schnorr::Signature::from_slice(&[7u8; 64]).unwrap();
    let event = gift_wrap().id;
    let mint = url::Url::from_str("https://mint.example").unwrap();
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.client.expect_mint_url().return_const(mint.clone());
    ctx.pocket
        .expect_receive_proofs()
        .withf(move |_, _, _, config| {
            config.transaction.as_ref().map(|tx| tx.id)
                == Some(derived_tx_id(event.as_bytes(), b"receive"))
        })
        .times(2)
        .returning(move |_, _, _, _| Ok((Amount::from(8), vec![], Some(commitment))));
    ctx.tx_repo.expect_load_tx().returning(|id| {
        Err(bcr_wallet_persistence::error::Error::TransactionNotFound(
            id,
        ))
    });
    let mut seq = mockall::Sequence::new();
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .in_sequence(&mut seq)
        .returning(|_| {
            Err(bcr_wallet_persistence::error::Error::BorshSerialization(
                "boom".into(),
            ))
        });
    ctx.tx_repo
        .expect_store_tx()
        .times(1)
        .in_sequence(&mut seq)
        .returning(|tx| Ok((tx.id, true)));
    ctx.pocket
        .expect_delete_swap_commitment()
        .with(mockall::predicate::eq(commitment))
        .times(1)
        .in_sequence(&mut seq)
        .return_const(());
    let (_info, _keyset, proofs) = test_keyset_and_proofs(&[Amount::from(8)]);
    let wlt = wallet(ctx).await;
    let receive = || async {
        wlt.read()
            .await
            .receive_proofs(
                proofs.clone(),
                CurrencyUnit::Sat,
                mint.clone(),
                0,
                None,
                PaymentType::Contact,
                TransactionStatus::Settled,
                None,
                None,
                Some(event),
            )
            .await
    };

    assert!(receive().await.is_err());
    assert_eq!(
        receive().await.unwrap(),
        derived_tx_id(event.as_bytes(), b"receive")
    );
}

#[tokio::test]
async fn recovered_receive_stores_its_transaction_before_its_commitment_is_deleted() {
    let mut ctx = wallet_ctx();
    let commitment = secp256k1::schnorr::Signature::from_slice(&[7u8; 64]).unwrap();
    let tx = reclaimable_tx(Amount::from(8));
    let (recovered, id) = (tx.clone(), tx.id);
    ctx.pocket
        .expect_check_pending_commitments()
        .times(2)
        .returning(move |_, _| Ok(vec![(recovered.clone(), commitment)]));
    let mut seq = mockall::Sequence::new();
    ctx.tx_repo
        .expect_load_tx()
        .times(1)
        .in_sequence(&mut seq)
        .returning(|id| {
            Err(bcr_wallet_persistence::error::Error::TransactionNotFound(
                id,
            ))
        });
    ctx.tx_repo
        .expect_store_tx()
        .withf(move |stored| stored.id == id)
        .times(1)
        .in_sequence(&mut seq)
        .returning(|tx| Ok((tx.id, true)));
    ctx.pocket
        .expect_delete_swap_commitment()
        .with(mockall::predicate::eq(commitment))
        .times(1)
        .in_sequence(&mut seq)
        .return_const(());
    ctx.tx_repo
        .expect_load_tx()
        .times(1)
        .in_sequence(&mut seq)
        .returning(move |_| Ok(tx.clone()));
    ctx.pocket
        .expect_delete_swap_commitment()
        .times(1)
        .in_sequence(&mut seq)
        .return_const(());
    let wlt = wallet(ctx).await;

    wlt.read().await.check_pending_commitments().await.unwrap();
    wlt.read().await.check_pending_commitments().await.unwrap();
}

#[tokio::test]
async fn repeated_reclaim_keeps_the_stored_reclaim_transaction() {
    let mut ctx = wallet_ctx();
    let tx = reclaimable_tx(Amount::from(4));
    let reclaim_id = derived_tx_id(tx.id.as_bytes(), b"reclaim");
    let stored = Transaction {
        id: reclaim_id,
        memo: Some("edited".to_owned()),
        ..tx.clone()
    };
    ctx.tx_repo
        .expect_load_tx()
        .with(mockall::predicate::eq(reclaim_id))
        .returning(move |_| Ok(stored.clone()));
    ctx.tx_repo.expect_store_tx().never();
    ctx.tx_repo
        .expect_update_status()
        .times(1)
        .returning(|_, status| Ok(Some(status)));
    ctx.tx_repo
        .expect_link_txs()
        .times(1)
        .returning(|_, _, _| Ok(()));
    let wlt = wallet(ctx).await;

    wlt.read()
        .await
        .record_reclaim(&tx, Amount::from(4))
        .await
        .unwrap();
}

#[tokio::test]
async fn sync_deadline_finishes_inflight_reclaim_and_starts_no_other() {
    let mut ctx = wallet_ctx();
    let events = [gift_wrap(), gift_wrap(), gift_wrap()];
    let requests: Vec<_> = events
        .iter()
        .map(|event| (event.id, Uuid::new_v4()))
        .collect();
    let slow = requests[1].1;
    ctx.nostr_repo.expect_release_push_claim().never();
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(|| Ok(vec![]));
    ctx.nostr_repo
        .expect_current_offset()
        .returning(|| Ok(nostr::types::Timestamp::zero()));
    let all = events.to_vec();
    ctx.nostr_transport
        .expect_fetch_gift_wraps_since()
        .returning(move |_| Ok(all.clone()));
    expect_claims_once_per_event(&mut ctx);
    expect_decoded_requests(&mut ctx, requests.clone());
    ctx.nostr_repo
        .expect_complete_push_claim()
        .times(3)
        .returning(|_, _| Ok(()));
    ctx.payment_request_repo
        .expect_add_payment_request()
        .returning(move |request| {
            if request.id == slow {
                std::thread::sleep(Duration::from_millis(400));
            }
            Ok(())
        });
    let (app, _) = app_with_wallet(wallet(ctx).await).await;

    let first = app.sync_once(deadline_in(200)).await;

    assert_eq!(request_ids(&first), vec![requests[0].1, slow]);
    assert!(first.timed_out);

    let second = app.sync_once(deadline_in(5000)).await;

    assert_eq!(request_ids(&second), vec![requests[2].1]);
    assert!(!second.timed_out);
}

#[tokio::test(start_paused = true)]
async fn sync_deadline_stops_a_stalled_relay_fetch() {
    let mut ctx = wallet_ctx();
    ctx.stall_catch_up = true;
    let retried = gift_wrap();
    let due = retried.id;
    let request = Uuid::new_v4();
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(move || Ok(vec![due.to_hex()]));
    ctx.nostr_transport
        .expect_fetch_gift_wraps()
        .returning(move |_| Ok(vec![retried.clone()]));
    expect_claims_once_per_event(&mut ctx);
    expect_decoded_requests(&mut ctx, vec![(due, request)]);
    ctx.nostr_repo
        .expect_complete_push_claim()
        .returning(|_, _| Ok(()));
    let _stored = record_stored_payment_requests(&mut ctx);
    ctx.nostr_repo
        .expect_current_offset()
        .returning(|| Ok(nostr::types::Timestamp::zero()));
    let (app, _) = app_with_wallet(wallet(ctx).await).await;

    let report = app.sync_once(deadline_in(1000)).await;

    assert_eq!(request_ids(&report), vec![request]);
    assert!(report.timed_out);
}

async fn one_event_wallet() -> (
    Arc<RwLock<Wallet>>,
    tokio::sync::mpsc::UnboundedReceiver<Uuid>,
) {
    let mut ctx = wallet_ctx();
    let events = vec![gift_wrap()];
    let decoded: Vec<_> = events.iter().map(|e| (e.id, Uuid::new_v4())).collect();
    let due: Vec<String> = events.iter().map(|e| e.id.to_hex()).collect();
    ctx.nostr_repo
        .expect_due_push_retries()
        .returning(move || Ok(due.clone()));
    ctx.nostr_repo
        .expect_current_offset()
        .returning(|| Ok(nostr::types::Timestamp::zero()));
    let (named, missed) = (events.clone(), events.clone());
    ctx.nostr_transport
        .expect_fetch_gift_wraps()
        .returning(move |_| Ok(named.clone()));
    ctx.nostr_transport
        .expect_fetch_gift_wraps_since()
        .returning(move |_| Ok(missed.clone()));
    expect_claims_once_per_event(&mut ctx);
    expect_decoded_requests(&mut ctx, decoded);
    ctx.nostr_repo
        .expect_complete_push_claim()
        .times(1)
        .returning(|_, _| Ok(()));
    let stored = record_stored_payment_requests(&mut ctx);
    (wallet(ctx).await, stored)
}

#[tokio::test]
async fn mint_without_an_amount_names_the_mint_minimum() {
    for (configured, minimum) in [(1000, 2000), (3000, 3000)] {
        assert_mint_without_an_amount_names(configured, minimum).await;
    }
}

async fn assert_mint_without_an_amount_names(configured: u64, minimum: u64) {
    let mut ctx = wallet_ctx();
    let minimum = bitcoin::Amount::from_sat(minimum);
    ctx.client
        .expect_get_mint_onchain_config()
        .times(1)
        .returning(move || {
            Ok(bcr_common::wire::mint::OnchainMintConfigResponse {
                min_mint_threshold: bitcoin::Amount::from_sat(configured),
                mint_quote_expiry_seconds: 0,
                min_confirmations: 1,
                reclaim_fee: bitcoin::Amount::ZERO,
            })
        });
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.pocket
        .expect_mint_onchain()
        .withf(move |amount, _, _| *amount == minimum)
        .times(1)
        .returning(|amount, _, _| {
            Ok(bcr_wallet_core::types::MintSummary {
                quote_id: Uuid::new_v4(),
                amount,
                address: "tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0"
                    .parse()
                    .unwrap(),
                expiry: 0,
            })
        });
    let summary = wallet(ctx).await.read().await.mint(None).await.unwrap();
    assert_eq!(summary.amount, minimum);
}

mod crash;

/// The SAT default pocket has no expectations: reaching it panics.
async fn wallet_with_eur_pocket(ctx: MockWalletCtx, eur: MockUnitPocket) -> Arc<RwLock<Wallet>> {
    let wlt = wallet(ctx).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (
                CurrencyUnit::Sat,
                maintenance_test_slot(MockUnitPocket::new()),
            ),
            (CurrencyUnit::Eur, maintenance_test_slot(eur)),
        ]),
    );
    wlt
}

#[tokio::test]
async fn onchain_calls_are_unsupported_without_a_sat_pocket() {
    let wlt = wallet(wallet_ctx()).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Eur,
        PocketSlots::from([(
            CurrencyUnit::Eur,
            maintenance_test_slot(MockUnitPocket::new()),
        )]),
    );
    let wlt = wlt.read().await;
    let sat = bitcoin::Amount::from_sat;
    let address = "tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0"
        .parse()
        .unwrap();
    let melt = wlt
        .prepare_melt(sat(1000), sat(1), sat(1), address, None)
        .await;
    assert!(matches!(melt, Err(Error::Unsupported(_))));
    let mint = wlt.mint(Some(sat(1000))).await;
    assert!(matches!(mint, Err(Error::Unsupported(_))));
    let reclaim = wlt.reclaim_mint(Uuid::new_v4()).await;
    assert!(matches!(reclaim, Err(Error::Unsupported(_))));

    // the background jobs have nothing to do
    assert!(wlt.check_pending_mints().await.unwrap().is_empty());
    assert!(wlt.mint_quotes().await.unwrap().is_empty());
    wlt.check_pending_melt_commitments().await.unwrap();
}

#[tokio::test]
async fn eur_default_wallet_mints_and_melts_onchain_in_its_sat_pocket() {
    let mut ctx = wallet_ctx();
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_get_credit_exchange_fee_ppk()
        .returning(|| Ok(0));
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://mint.example").unwrap());
    ctx.tx_repo.expect_store_tx().times(2).returning(|tx| {
        assert_eq!(tx.unit, CurrencyUnit::Sat);
        Ok((tx.id, true))
    });
    let mut sat = MockUnitPocket::new();
    sat.expect_prepare_onchain_melt()
        .times(1)
        .returning(|_, _, _, _, _, _, _, _| {
            Ok(bcr_wallet_core::types::MeltSummary {
                unit: CurrencyUnit::Sat,
                ..bcr_wallet_core::types::MeltSummary::new()
            })
        });
    sat.expect_check_pending_mints().times(1).returning(|_| {
        let minted = crate::pocket::unit::CheckPendingMintResult {
            amount: Amount::from(8),
            fee: Amount::ZERO,
            ys: vec![],
        };
        Ok(BTreeMap::from([(Uuid::new_v4(), minted)]))
    });
    sat.expect_finish_reclaims().times(1).returning(|_| {
        let reclaimed = crate::pocket::unit::CheckPendingMintResult {
            amount: Amount::from(4),
            fee: Amount::ZERO,
            ys: vec![],
        };
        Ok(vec![(Uuid::new_v4(), reclaimed)])
    });
    let wlt = wallet(ctx).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Eur,
        PocketSlots::from([
            (CurrencyUnit::Sat, maintenance_test_slot(sat)),
            (
                CurrencyUnit::Eur,
                maintenance_test_slot(MockUnitPocket::new()),
            ),
        ]),
    );
    let wlt = wlt.read().await;
    let sat = bitcoin::Amount::from_sat;
    let address = "tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0"
        .parse()
        .unwrap();
    let melt = wlt
        .prepare_melt(sat(1000), sat(1), sat(1), address, None)
        .await
        .unwrap();
    assert_eq!(melt.unit, CurrencyUnit::Sat);
    assert_eq!(wlt.check_pending_mints().await.unwrap().len(), 2);
}

fn eur_keyset_and_proof(amount: u64) -> (KeySetInfo, cashu::Proof) {
    let (info, entry) = balance_test_journal_entry(CurrencyUnit::Eur, [7; 32], amount, None);
    (info, entry.proof)
}

fn expect_eur_prepare(eur: &mut MockUnitPocket) {
    eur.expect_prepare_send().times(1).returning(|amount, _| {
        Ok(bcr_wallet_core::types::SendSummary {
            amount,
            unit: CurrencyUnit::Eur,
            ..bcr_wallet_core::types::SendSummary::new()
        })
    });
}

#[tokio::test]
async fn eur_token_payment_uses_the_eur_pocket() {
    let mut ctx = wallet_ctx();
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://mint.example").unwrap());
    ctx.tx_repo.expect_store_tx().times(1).returning(|tx| {
        assert_eq!(tx.unit, CurrencyUnit::Eur);
        Ok((tx.id, true))
    });
    let mut eur = MockUnitPocket::new();
    expect_eur_prepare(&mut eur);
    eur.expect_send_proofs()
        .times(1)
        .returning(|_, _, _, _| Ok(Default::default()));
    let wlt = wallet_with_eur_pocket(ctx, eur).await;

    let wlt = wlt.read().await;
    let summary = wlt
        .prepare_pay_by_token(Amount::from(5), CurrencyUnit::Eur, None)
        .await
        .unwrap();
    let (_, token) = wlt.pay(summary.request_id, 123).await.unwrap();

    assert_eq!(token.unwrap().unit(), Some(CurrencyUnit::Eur));
}

#[tokio::test]
async fn eur_payment_request_is_prepared_by_the_eur_pocket() {
    let mut ctx = wallet_ctx();
    let req = PaymentRequest {
        unit: CurrencyUnit::Eur,
        ..payment_request_with(
            Uuid::new_v4(),
            PaymentRequestDirection::Incoming,
            PaymentRequestState::Pending,
        )
    };
    let req_id = req.id;
    ctx.payment_request_repo
        .expect_get_payment_request()
        .returning(move |_| Ok(Some(req.clone())));
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    let mut eur = MockUnitPocket::new();
    expect_eur_prepare(&mut eur);
    let wlt = wallet_with_eur_pocket(ctx, eur).await;

    let wlt = wlt.read().await;
    let summary = wlt.prepare_pay_payment_request(req_id).await.unwrap();

    let payment = wlt.current_payments.take(summary.request_id).unwrap();
    assert_eq!(payment.unit, CurrencyUnit::Eur);
}

#[tokio::test]
async fn eur_token_is_received_into_the_eur_pocket() {
    let mut ctx = wallet_ctx();
    let mint_url = url::Url::from_str("https://mint.example").unwrap();
    let (info, proof) = eur_keyset_and_proof(8);
    let y = proof.y().unwrap();
    ctx.client
        .expect_get_mint_keysets()
        .returning(move || Ok(vec![info.clone()]));
    ctx.client.expect_mint_url().return_const(mint_url.clone());
    ctx.tx_repo.expect_store_tx().times(1).returning(|tx| {
        assert_eq!(tx.unit, CurrencyUnit::Eur);
        Ok((tx.id, true))
    });
    let mut eur = MockUnitPocket::new();
    eur.expect_receive_proofs()
        .times(1)
        .returning(move |_, _, _, _| Ok((Amount::from(8), vec![y], None)));
    let wlt = wallet_with_eur_pocket(ctx, eur).await;
    let token = Token::new_bitcr(
        to_mint_url(&mint_url),
        vec![proof.try_into().unwrap()],
        None,
        CurrencyUnit::Eur,
    );

    wlt.read().await.receive_token(token, 123).await.unwrap();
}

#[tokio::test]
async fn receive_token_rejects_a_unit_without_a_pocket() {
    let (_, proof) = eur_keyset_and_proof(8);
    let token = Token::new_bitcr(
        cashu::MintUrl::from_str("https://mint.example").unwrap(),
        vec![proof.try_into().unwrap()],
        None,
        CurrencyUnit::Eur,
    );
    let mut ctx = wallet_ctx();
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://mint.example").unwrap());
    ctx.client
        .expect_get_mint_keysets()
        .returning(|| Ok(vec![]));
    let wlt = wallet(ctx).await;

    let res = wlt.read().await.receive_token(token, 123).await;

    assert!(matches!(res, Err(Error::InvalidCurrencyUnit(u)) if u == "eur"));
}

#[tokio::test]
async fn a_unit_the_mint_added_opens_its_pocket_on_receipt() {
    let (info, proof) = eur_keyset_and_proof(8);
    let mint = url::Url::from_str("https://mint.example").unwrap();
    let mut eur = MockUnitPocket::new();
    eur.expect_receive_proofs()
        .times(1)
        .returning(|_, _, proofs, _| Ok((proofs.total_amount().unwrap(), vec![], None)));
    let mut ctx = wallet_ctx();
    ctx.client.expect_mint_url().return_const(mint.clone());
    ctx.client
        .expect_get_mint_keysets()
        .returning(move || Ok(vec![info.clone()]));
    ctx.tx_repo
        .expect_store_tx()
        .withf(|tx| tx.unit == CurrencyUnit::Eur)
        .returning(|tx| Ok((tx.id, true)));
    let wlt = wallet(ctx).await;
    let slot = std::sync::Mutex::new(Some(maintenance_test_slot(eur)));
    wlt.write().await.pocket_factory =
        Arc::new(move |_, _| Ok(slot.lock().unwrap().take().expect("opened once")));
    let token = Token::new_bitcr(
        cashu::MintUrl::from_str(mint.as_str()).unwrap(),
        vec![proof.try_into().unwrap()],
        None,
        CurrencyUnit::Eur,
    );

    let wlt = wlt.read().await;
    wlt.receive_token(token, 123).await.unwrap();

    assert!(wlt.pockets.get(&CurrencyUnit::Eur).is_ok());
}

#[tokio::test]
async fn a_payment_without_proofs_opens_no_pocket() {
    let wlt = wallet(wallet_ctx()).await;
    let wlt = wlt.read().await;
    let res = wlt
        ._receive_proofs(
            &HashMap::new(),
            vec![],
            CurrencyUnit::Eur,
            url::Url::from_str("https://alpha.test").unwrap(),
            Some((ConnectedMintsResponse { mints: vec![] }, HashMap::new())),
            123,
            None,
            PaymentType::Contact,
            TransactionStatus::Settled,
            None,
            None,
            None,
        )
        .await;

    assert!(matches!(res, Err(Error::EmptyToken(_))));
    assert!(wlt.pockets.get(&CurrencyUnit::Eur).is_err());
}

#[tokio::test]
async fn foreign_proofs_of_another_unit_are_refused_before_the_exchange() {
    use bcr_wallet_core::util::to_keyset;
    let (info, keyset) = test_keyset(CurrencyUnit::Eur, [7; 32], None);
    let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8)]);
    let active = HashMap::from([(info.id, info)]);
    let inactive = HashMap::new();
    for active_infos in [active, inactive] {
        let mut alpha = MockClowderMintConnector::new();
        let served = to_keyset(&keyset, None);
        alpha
            .expect_get_mint_keyset()
            .returning(move |_| Ok(served.clone()));
        let alpha: Arc<dyn ClowderMintConnector> = Arc::new(alpha);
        let wlt = wallet(wallet_ctx()).await;
        wlt.write().await.client_factory = Arc::new(move |_| alpha.clone());

        let res = wlt
            .read()
            .await
            ._receive_proofs(
                &HashMap::new(),
                proofs.clone(),
                CurrencyUnit::Sat,
                url::Url::from_str("https://alpha.test").unwrap(),
                Some((ConnectedMintsResponse { mints: vec![] }, active_infos)),
                123,
                None,
                PaymentType::Token,
                TransactionStatus::Settled,
                None,
                None,
                None,
            )
            .await;

        assert!(matches!(res, Err(Error::InvalidCurrencyUnit(u)) if u == "eur"));
    }
}

#[tokio::test]
async fn the_unit_of_an_inactive_foreign_keyset_is_verified_at_its_mint() {
    use bcr_wallet_core::util::to_keyset;
    let alpha_url = url::Url::from_str("https://alpha.test").unwrap();
    let (info, keyset) = test_keyset(CurrencyUnit::Eur, [7; 32], None);
    let kid = info.id;
    let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8)]);
    let genuine = to_keyset(&keyset, None);
    let relabeled = ecash::KeySet {
        unit: CurrencyUnit::Sat.try_into().unwrap(),
        ..genuine.clone()
    };
    let check = async |served: Option<ecash::KeySet>, unit: CurrencyUnit| {
        let mut alpha = MockClowderMintConnector::new();
        alpha
            .expect_get_mint_keyset()
            .with(mockall::predicate::eq(kid))
            .times(1)
            .return_once(move |_| served.ok_or_else(unreachable_mint));
        let alpha: Arc<dyn ClowderMintConnector> = Arc::new(alpha);
        let wlt = wallet(wallet_ctx()).await;
        wlt.write().await.client_factory = Arc::new(move |_| alpha.clone());
        let wlt = wlt.read().await;
        wlt.check_foreign_unit(&proofs, &unit, &alpha_url, &HashMap::new())
            .await
    };

    check(Some(genuine.clone()), CurrencyUnit::Eur)
        .await
        .unwrap();
    let refused = check(Some(genuine), CurrencyUnit::Sat).await;
    assert!(matches!(refused, Err(Error::InvalidCurrencyUnit(u)) if u == "eur"));
    let forged = check(Some(relabeled), CurrencyUnit::Sat).await;
    assert!(matches!(forged, Err(Error::UnknownKeysetId(id)) if id == kid));
    let unreachable = check(None, CurrencyUnit::Sat).await;
    assert!(matches!(unreachable, Err(Error::Mint(_))));
}

#[tokio::test]
async fn foreign_mint_proofs_are_reclaimed_by_their_own_pocket() {
    let mut ctx = wallet_ctx();
    let (info, proof) = eur_keyset_and_proof(8);
    let y = proof.y().unwrap();
    ctx.client
        .expect_get_clowder_betas()
        .returning(|| Ok(vec![]));
    ctx.client
        .expect_mint_url()
        .return_const(url::Url::from_str("https://mint.example").unwrap());
    ctx.client
        .expect_get_mint_keysets()
        .returning(move || Ok(vec![info.clone()]));
    ctx.client.expect_post_check_state().returning(|req| {
        Ok(req
            .ys
            .into_iter()
            .map(|y| cashu::ProofState {
                y,
                state: cashu::State::Unspent,
                witness: None,
            })
            .collect())
    });
    ctx.tx_repo
        .expect_store_tx()
        .returning(|tx| Ok((tx.id, true)));
    let mut eur = MockUnitPocket::new();
    eur.expect_fetch_foreign_mint_proofs().return_once(move || {
        Ok(vec![ForeignMintProof {
            clowder_id: test_pub_key(),
            proof,
            reason: ForeignMintProofReason::MintOffline,
        }])
    });
    eur.expect_receive_proofs()
        .times(1)
        .returning(move |_, _, _, _| Ok((Amount::from(8), vec![y], None)));
    eur.expect_delete_foreign_mint_proofs()
        .times(1)
        .returning(|_, _| ());
    let mut sat = MockUnitPocket::new();
    sat.expect_fetch_foreign_mint_proofs()
        .times(1)
        .returning(|| Ok(vec![]));
    let wlt = wallet(ctx).await;
    wlt.write().await.pockets = Pockets::new(
        CurrencyUnit::Sat,
        PocketSlots::from([
            (CurrencyUnit::Sat, maintenance_test_slot(sat)),
            (CurrencyUnit::Eur, maintenance_test_slot(eur)),
        ]),
    );

    let reclaimed = wlt
        .read()
        .await
        .reclaim_foreign_mint_proofs()
        .await
        .unwrap();

    assert_eq!(
        reclaimed,
        BTreeMap::from([
            (CurrencyUnit::Sat, Amount::ZERO),
            (CurrencyUnit::Eur, Amount::from(8)),
        ])
    );
}
