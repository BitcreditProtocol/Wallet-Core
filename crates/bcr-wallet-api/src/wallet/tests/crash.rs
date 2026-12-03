use super::*;
use bcr_wallet_persistence::{
    MigrationJournalRepository, NostrRepository, TransactionRepository,
    redb::{create_db, nostr::NostrDB, pocket::PocketDB, transaction::TransactionDB},
};
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Mutex as StdMutex,
    task::Context,
};

const AWAIT_LIMIT: usize = 400;
const SETTLE: Duration = Duration::from_millis(50);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("crash-consistency-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Wake(tokio::sync::Notify);

impl futures::task::ArcWake for Wake {
    fn wake_by_ref(this: &Arc<Self>) {
        this.0.notify_one();
    }
}

async fn drive_then_forget<F: Future>(fut: F, awaits: usize) -> bool {
    let wake = Arc::new(Wake(tokio::sync::Notify::new()));
    let waker = futures::task::waker(wake.clone());
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(fut);
    for pending in 1..=awaits {
        if fut.as_mut().poll(&mut cx).is_ready() {
            return true;
        }
        if pending == awaits {
            std::mem::forget(fut);
            tokio::time::sleep(SETTLE).await;
            return false;
        }
        tokio::time::timeout(Duration::from_secs(10), wake.0.notified())
            .await
            .expect("the future is woken");
    }
    unreachable!("awaits is at least one")
}

fn keys() -> secp256k1::Keypair {
    let secret = secp256k1::SecretKey::from_slice(&[7u8; 32]).unwrap();
    secp256k1::Keypair::from_secret_key(SECP256K1, &secret)
}

fn open_db(path: &Path) -> Arc<bcr_wallet_persistence::redb::Database> {
    Arc::new(create_db(path).unwrap())
}

fn crash_image(from: &Path, to: &Path) {
    std::fs::copy(from, to).unwrap();
}

async fn crash_wallet(
    client: Arc<dyn ClowderMintConnector>,
    debit: MockDebitPocket,
    journal: Arc<dyn MigrationJournalRepository>,
    tx_repo: Arc<dyn TransactionRepository>,
    nostr_repo: Arc<dyn NostrRepository>,
    transport: MockTransport,
) -> Arc<RwLock<Wallet>> {
    Wallet::new(
        bitcoin::Network::Testnet,
        client,
        HashMap::new(),
        tx_repo,
        Arc::new(MockContactStoreApi::new()),
        Arc::new(MockPaymentRequestStoreApi::new()),
        Box::new(debit),
        journal,
        "wallet-1".to_owned(),
        "w-1".to_owned(),
        test_pub_key(),
        test_pub_key(),
        BTreeMap::new(),
        Arc::new(|url| Arc::new(HttpClientExt::new(url, Default::default()))),
        time::Duration::seconds(60),
        Arc::new(transport),
        NostrEventChannel::new(),
        nostr_repo,
        Arc::new(MockConsumer::new()),
        Default::default(),
    )
    .await
}

struct SyncWorld {
    events: Vec<nostr::event::Event>,
    decoded: HashMap<EventId, bcr_wallet_transport::NostrWalletEvent>,
    amounts: Vec<u64>,
    credited: Arc<StdMutex<HashMap<cashu::PublicKey, Amount>>>,
    committed: Arc<StdMutex<HashSet<secp256k1::schnorr::Signature>>>,
}

fn commitment_of(ys: &[cashu::PublicKey]) -> secp256k1::schnorr::Signature {
    let x = &ys[0].to_bytes()[1..];
    secp256k1::schnorr::Signature::from_slice(&[x, x].concat()).unwrap()
}

struct SyncStore {
    nostr: Arc<NostrDB>,
    txs: Arc<TransactionDB>,
    wallet: Arc<RwLock<Wallet>>,
}

impl SyncWorld {
    fn new() -> Self {
        let amounts = vec![1u64, 2, 4];
        let base = nostr::types::Timestamp::now().as_secs() - 1000;
        let mint = url::Url::from_str("https://mint.example").unwrap();
        let mut events = Vec::new();
        let mut decoded = HashMap::new();
        for (i, amount) in amounts.iter().enumerate() {
            use nostr::event::FinalizeEvent;
            let event = nostr::event::EventBuilder::new(nostr::event::Kind::GiftWrap, "")
                .custom_created_at(nostr::types::Timestamp::from_secs(base + 10 * i as u64))
                .finalize(&nostr::key::Keys::generate())
                .unwrap();
            let mut payment = contact_payment(*amount, &mint);
            if let bcr_wallet_transport::NostrWalletEvent::ContactPayment { event_id, .. } =
                &mut payment
            {
                *event_id = event.id;
            }
            decoded.insert(event.id, payment);
            events.push(event);
        }
        Self {
            events,
            decoded,
            amounts,
            credited: Default::default(),
            committed: Default::default(),
        }
    }

    fn id(&self, i: usize) -> String {
        self.events[i].id.to_hex()
    }

    fn transport(&self) -> MockTransport {
        let mut transport = MockTransport::new();
        transport.expect_relays().return_const(vec![]);
        let events = self.events.clone();
        transport
            .expect_fetch_gift_wraps_since()
            .returning(move |since| {
                Ok(events
                    .iter()
                    .filter(|e| e.created_at >= since)
                    .cloned()
                    .collect())
            });
        let events = self.events.clone();
        transport.expect_fetch_gift_wraps().returning(move |ids| {
            Ok(events
                .iter()
                .filter(|e| ids.contains(&e.id))
                .cloned()
                .collect())
        });
        let decoded = self.decoded.clone();
        transport
            .expect_decode_gift_wrap()
            .returning(move |event| Ok(decoded.get(&event.id).cloned()));
        transport
    }

    fn pocket(&self) -> MockDebitPocket {
        let mut pocket = MockDebitPocket::new();
        pocket.expect_unit().return_const(CurrencyUnit::Sat);
        let (credited, committed) = (self.credited.clone(), self.committed.clone());
        pocket
            .expect_receive_proofs()
            .returning(move |_, _, proofs, _| {
                let ys: Vec<_> = proofs.iter().map(|p| p.y().unwrap()).collect();
                let commitment = commitment_of(&ys);
                let mut credited = credited.lock().unwrap();
                if !committed.lock().unwrap().contains(&commitment) {
                    if ys.iter().any(|y| credited.contains_key(y)) {
                        return Err(Error::Swap("proofs already spent".into()));
                    }
                    credited.extend(ys.iter().copied().zip(proofs.iter().map(|p| p.amount)));
                    committed.lock().unwrap().insert(commitment);
                }
                Ok((proofs.total_amount().unwrap(), ys, Some(commitment)))
            });
        let committed = self.committed.clone();
        pocket
            .expect_delete_swap_commitment()
            .returning(move |commitment| {
                committed.lock().unwrap().remove(&commitment);
            });
        pocket
    }

    fn balance(&self) -> u64 {
        self.credited
            .lock()
            .unwrap()
            .values()
            .map(|a| u64::from(*a))
            .sum()
    }

    async fn open(&self, path: &Path) -> SyncStore {
        let db = open_db(path);
        let nostr = Arc::new(NostrDB::new(db.clone(), "w-1", keys()).unwrap());
        let txs = Arc::new(TransactionDB::new(db.clone(), "w-1").unwrap());
        let journal = Arc::new(PocketDB::new(db, "w-1", &CurrencyUnit::Sat, keys()).unwrap());
        let mut client = MockClowderMintConnector::new();
        client
            .expect_mint_url()
            .return_const(url::Url::from_str("https://mint.example").unwrap());
        client.expect_get_mint_keysets().returning(|| Ok(vec![]));
        let wallet = crash_wallet(
            Arc::new(client),
            self.pocket(),
            journal,
            txs.clone(),
            nostr.clone(),
            self.transport(),
        )
        .await;
        SyncStore { nostr, txs, wallet }
    }

    async fn unsettled(&self, store: &SyncStore) -> Vec<usize> {
        let mut open = Vec::new();
        for i in 0..self.events.len() {
            let claim = store.nostr.push_claim(&self.id(i)).await.unwrap();
            if !claim.is_some_and(|c| c.completed_at.is_some()) {
                open.push(i);
            }
        }
        open
    }

    async fn assert_transactions_unique(&self, store: &SyncStore) -> Vec<Transaction> {
        let txs = store.txs.list_txs().await.unwrap();
        let mut seen = HashSet::new();
        for tx in &txs {
            let event = tx.nostr_event_id.expect("only received events are stored");
            assert!(seen.insert(event), "event {event} stored twice");
            assert!(self.decoded.contains_key(&event));
        }
        assert!(self.balance() <= self.amounts.iter().sum::<u64>());
        txs
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_consistency_sync_forget_at_each_await() {
    let mut forgotten = 0;
    for awaits in 1..=AWAIT_LIMIT {
        let scratch = Scratch::new();
        let world = SyncWorld::new();
        let live = scratch.file("live.redb");
        let first = world.open(&live).await;

        let wallet = first.wallet.clone();
        let finished = drive_then_forget(
            async move {
                let mut run = SyncRun::default();
                wallet.read().await.sync_once(&mut run).await.unwrap()
            },
            awaits,
        )
        .await;
        forgotten += usize::from(!finished);

        let image = scratch.file("image.redb");
        let probe = scratch.file("probe.redb");
        crash_image(&live, &image);
        crash_image(&live, &probe);

        let reopened = world.open(&image).await;
        let unsettled = world.unsettled(&reopened).await;
        let offset = reopened.nostr.current_offset().await.unwrap().as_secs();
        for i in &unsettled {
            assert!(
                offset <= world.events[*i].created_at.as_secs(),
                "forgotten at await {awaits}: the offset passed unprocessed event {i}"
            );
        }

        let probing = world.open(&probe).await;
        for i in &unsettled {
            probing
                .nostr
                .expire_push_claim(&world.id(*i))
                .await
                .unwrap();
            assert!(
                matches!(
                    probing.nostr.claim_push_event(&world.id(*i)).await.unwrap(),
                    PushClaimState::Claimed(_)
                ),
                "forgotten at await {awaits}: the expired claim of event {i} is not claimable"
            );
        }

        reopened
            .wallet
            .read()
            .await
            .sync_once(&mut SyncRun::default())
            .await
            .unwrap();
        world.assert_transactions_unique(&reopened).await;

        for i in world.unsettled(&reopened).await {
            reopened
                .nostr
                .expire_push_claim(&world.id(i))
                .await
                .unwrap();
        }
        reopened
            .wallet
            .read()
            .await
            .sync_once(&mut SyncRun::default())
            .await
            .unwrap();

        let txs = world.assert_transactions_unique(&reopened).await;
        assert_eq!(txs.len(), world.events.len(), "forgotten at await {awaits}");
        assert_eq!(
            world.balance(),
            world.amounts.iter().sum::<u64>(),
            "forgotten at await {awaits}"
        );
        assert!(world.unsettled(&reopened).await.is_empty());
        assert!(reopened.nostr.due_push_retries().await.unwrap().is_empty());
        assert_eq!(
            reopened.nostr.current_offset().await.unwrap(),
            world.events.last().unwrap().created_at
        );
        if finished {
            break;
        }
    }
    assert!(forgotten > 5, "only {forgotten} await points were reached");
}

fn mint_pocket(received: Arc<StdMutex<Vec<cashu::Proof>>>) -> MockDebitPocket {
    let mut pocket = MockDebitPocket::new();
    pocket.expect_unit().return_const(CurrencyUnit::Sat);
    let swapped = received.clone();
    pocket
        .expect_receive_proofs()
        .returning(move |_, _, proofs, _| {
            let mut swapped = swapped.lock().unwrap();
            let spent: HashSet<cashu::PublicKey> =
                swapped.iter().filter_map(|p| p.y().ok()).collect();
            if proofs
                .iter()
                .any(|p| p.y().is_ok_and(|y| spent.contains(&y)))
            {
                return Err(Error::Swap("proofs already spent".into()));
            }
            let amount = proofs.total_amount().unwrap();
            swapped.extend(proofs);
            Ok((amount, vec![], None))
        });
    pocket
        .expect_restore_local_proofs()
        .returning(|_, _| Ok(crate::pocket::RestoreSummary::default()));
    pocket
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_consistency_journal_forget_at_each_await() {
    let mut forgotten = 0;
    for awaits in 1..=AWAIT_LIMIT {
        let scratch = Scratch::new();
        let live = scratch.file("live.redb");
        let db = open_db(&live);
        let pdb = Arc::new(PocketDB::new(db.clone(), "w-1", &CurrencyUnit::Sat, keys()).unwrap());
        let txs = Arc::new(TransactionDB::new(db, "w-1").unwrap());
        let t = MigrationCtx::seeded(pdb, &[8], &[4]).await;
        let wlt = t.wallet(vec![], 0, false).await;
        let wlt = t.migrated(&wlt).await;
        wlt.read().await.finish_migration().await.unwrap();
        let mint = wlt.read().await.client.clone();

        let mut tx = reclaimable_tx(Amount::from(4));
        tx.ys = vec![t.y(1)];
        let tx_id = tx.id;
        txs.store_tx(tx).await.unwrap();
        {
            let mut w = wlt.write().await;
            w.tx_repo = txs.clone();
            w.debit = Box::new(mint_pocket(t.received.clone()));
        }

        let reclaiming = wlt.clone();
        let finished = drive_then_forget(
            async move { reclaiming.read().await.reclaim_tx(tx_id).await },
            awaits,
        )
        .await;
        forgotten += usize::from(!finished);

        let image = scratch.file("image.redb");
        crash_image(&live, &image);
        let db = open_db(&image);
        let pdb = Arc::new(PocketDB::new(db.clone(), "w-1", &CurrencyUnit::Sat, keys()).unwrap());
        let txs = Arc::new(TransactionDB::new(db, "w-1").unwrap());
        let reopened = crash_wallet(
            mint,
            mint_pocket(t.received.clone()),
            pdb.clone(),
            txs.clone(),
            Arc::new(MockNostrRepository::new()),
            MockTransport::new(),
        )
        .await;

        let swapped = t.received();
        assert!(
            swapped == Amount::from(8) || swapped == Amount::from(12),
            "forgotten at await {awaits}: {swapped} swapped in"
        );
        let rerun = reclaim_again(&reopened, tx_id).await;
        match rerun {
            Ok(amount) => assert_eq!(amount, Amount::from(4), "forgotten at await {awaits}"),
            Err(Error::TransactionCantBeReclaimed(id)) => {
                assert_eq!(id, tx_id);
                assert_eq!(
                    txs.load_tx(tx_id).await.unwrap().status,
                    TransactionStatus::Settled,
                    "forgotten at await {awaits}: reclaim refused while unsettled"
                );
            }
            Err(e) => panic!("forgotten at await {awaits}: reclaim failed with {e}"),
        }

        let received = t.received.lock().unwrap().clone();
        let distinct: HashSet<_> = received.iter().map(|p| p.y().unwrap()).collect();
        assert_eq!(
            distinct.len(),
            received.len(),
            "forgotten at await {awaits}: a proof was credited twice"
        );
        assert_eq!(
            t.received(),
            Amount::from(12),
            "forgotten at await {awaits}"
        );
        assert!(
            pdb.load()
                .await
                .unwrap()
                .values()
                .all(|e| matches!(e.state, MigrationJournalState::Swapped)),
            "forgotten at await {awaits}: the journal still holds an unswapped entry"
        );

        let all = txs.list_txs().await.unwrap();
        assert_eq!(all.len(), 2, "forgotten at await {awaits}");
        let original = all.iter().find(|tx| tx.id == tx_id).unwrap();
        let reclaim = all.iter().find(|tx| tx.id != tx_id).unwrap();
        assert_eq!(original.status, TransactionStatus::Settled);
        assert_eq!(reclaim.status, TransactionStatus::Canceled);
        assert_eq!(original.linked_txs.len(), 1, "forgotten at await {awaits}");
        assert_eq!(original.linked_txs[0].tx_id, reclaim.id);
        assert_eq!(reclaim.linked_txs.len(), 1, "forgotten at await {awaits}");
        assert_eq!(reclaim.linked_txs[0].tx_id, tx_id);
        if finished {
            break;
        }
    }
    assert!(forgotten > 5, "only {forgotten} await points were reached");
}

async fn reclaim_again(wallet: &RwLock<Wallet>, tx_id: Uuid) -> Result<Amount> {
    wallet.read().await.reclaim_tx(tx_id).await
}
