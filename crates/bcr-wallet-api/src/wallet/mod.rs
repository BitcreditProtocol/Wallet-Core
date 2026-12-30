pub mod api;
pub mod pockets;
#[cfg(test)]
pub mod test_utils;
pub mod types;
pub mod util;

use crate::{
    ClowderMintConnector,
    error::{Error, Result},
    events::{EventBus, WalletEventKind},
    external::mint::ClientFactory,
    pocket::{Prepared, RestoreSummary, add_amounts, unit::UnitPocketApi},
    types::PaymentSummary,
    wallet::{
        api::WalletApi,
        pockets::{PocketFactory, PocketSlot, Pockets, held_units, offered_units},
        types::{
            JournalExchange, PayReference, SwapConfig, SyncReport, SyncedItem, WalletBalance,
            WalletBalances, WalletDetailedBalanceEntry, WalletPaymentType,
        },
        util::tx_can_be_refreshed,
    },
};
use bcr_common::{
    cashu::{self, Amount, CurrencyUnit, Proof, ProofsMethods},
    cdk_common::wallet::TransactionDirection,
    core::{NodeId, htlc, swap::wallet::prepare_swap},
    ecash::{self, KeySetInfo},
    wallet::{BitcrTokenV5, Token},
    wire::clowder::{self as wire_clowder, ConnectedMintResponse, ConnectedMintsResponse},
};
use bcr_wallet_core::{
    event::{
        ContactPaymentPayload, ContactPaymentRequestPayload, EventEnvelope,
        PaymentRequestActionKind, PaymentRequestActionPayload,
    },
    types::{
        ClowderBeta, ForeignMintProof, ForeignMintProofReason, ListTransactionsResult,
        PaymentRequest, PaymentRequestActionOrigin, PaymentRequestDirection, PaymentRequestState,
        PaymentRequestTransition, PaymentRequestTransitionOutcome, PaymentType, Transaction,
        TransactionCursor, TransactionFees, TransactionFilters, TransactionLinkReason,
        TransactionSort, TransactionStatus, WalletBeta, extract_fees_per_month,
    },
    util::{from_mint_url, to_mint_url},
};
use bcr_wallet_persistence::{
    ContactStoreApi, MigrationJournalEntry, MigrationJournalHeader, MigrationJournalState,
    NostrRepository, PaymentRequestStoreApi, PushClaimState, TransactionRepository,
};
use bcr_wallet_transport::{
    ConsumerApi, NostrEventChannel, NostrWalletEvent, TransportApi,
    push::{DeviceMethod, DeviceRequest},
};
use bitcoin::{
    base58,
    hashes::{Hash, sha256::Hash as Sha256},
    secp256k1,
};
use futures::{StreamExt, stream::FuturesUnordered};
use nostr::{
    event::EventId,
    nips::nip19::{Nip19Profile, ToBech32},
    types::RelayUrl,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::{Mutex, Notify, RwLock, broadcast};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const CHECK_STATE_CHUNK: usize = 100;
const PUSH_CLAIM_RENEW_SECS: u64 = 30;
const CATCH_UP_WINDOW_SECS: u64 = 7 * 24 * 60 * 60;

fn derived_tx_id(from: &[u8], purpose: &[u8]) -> Uuid {
    let hash = Sha256::hash(&[from, purpose].concat());
    Uuid::from_slice(&hash.as_byte_array()[..16]).expect("16 bytes")
}

fn catch_up_since(offset: nostr::types::Timestamp) -> nostr::types::Timestamp {
    let reached = offset.min(nostr::types::Timestamp::now()).as_secs();
    nostr::types::Timestamp::from_secs(reached.saturating_sub(CATCH_UP_WINDOW_SECS))
}

pub type NostrReceiver = broadcast::Receiver<NostrWalletEvent>;

pub struct NostrListener {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<NostrReceiver>,
    channel: NostrEventChannel,
}

impl NostrListener {
    pub async fn stop(self) -> NostrReceiver {
        self.cancel.cancel();
        match self.task.await {
            Ok(nostr_receiver) => nostr_receiver,
            Err(e) => {
                tracing::error!("Nostr event listener failed: {e}");
                self.channel.subscribe()
            }
        }
    }
}

/// Prepared payments by request id, token sends and onchain melts capped separately like the pocket
#[derive(Default)]
pub(crate) struct PreparedPayments {
    sends: Prepared<PayReference>,
    melts: Prepared<PayReference>,
}

impl PreparedPayments {
    pub(crate) fn insert(&self, rid: Uuid, pref: PayReference) {
        match pref.ptype {
            WalletPaymentType::OnChain => self.melts.insert(rid, pref),
            _ => self.sends.insert(rid, pref),
        }
    }

    pub(crate) fn take(&self, rid: Uuid) -> Option<PayReference> {
        self.sends.take(rid).or_else(|| self.melts.take(rid))
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.sends.len() + self.melts.len()
    }
}

pub struct Wallet {
    this: Weak<RwLock<Wallet>>,
    network: bitcoin::Network,
    client: Arc<dyn ClowderMintConnector>,
    mint_keyset_infos: std::sync::Mutex<HashMap<ecash::Id, KeySetInfo>>,
    betas: Vec<(WalletBeta, Arc<dyn ClowderMintConnector>)>,
    tx_repo: Arc<dyn TransactionRepository>,
    contact_repo: Arc<dyn ContactStoreApi>,
    payment_request_repo: Arc<dyn PaymentRequestStoreApi>,
    pockets: Pockets,
    pocket_factory: Arc<PocketFactory>,
    swapped_in: std::sync::Mutex<BTreeMap<CurrencyUnit, HashSet<cashu::PublicKey>>>,
    name: String,
    id: String,
    pub_key: secp256k1::PublicKey,
    current_payments: PreparedPayments,
    payment_request_paid: Arc<Notify>,
    clowder_id: secp256k1::PublicKey,
    client_factory: Arc<ClientFactory>,
    swap_expiry: time::Duration,
    nostr_transport: Arc<dyn TransportApi>,
    nostr_event_channel: NostrEventChannel,
    nostr_repo: Arc<dyn NostrRepository>,
    nostr_consumer_running: Arc<Mutex<bool>>,
    nostr_shutdown: CancellationToken,
    nostr_consumer: Arc<dyn ConsumerApi>,
    nostr_listener: std::sync::Mutex<Option<NostrListener>>,
    events: EventBus,
}

pub(crate) fn is_authentic_sender(
    claimed: &NodeId,
    sender: &nostr::key::PublicKey,
    network: bitcoin::Network,
) -> bool {
    bcr_wallet_push::is_authentic_sender(
        &bcr_wallet_push::ClaimedSender {
            network: claimed.network(),
            npub: claimed.npub(),
        },
        sender,
        network,
    )
}

impl Wallet {
    pub async fn new(
        network: bitcoin::Network,
        client: Arc<dyn ClowderMintConnector>,
        mint_keyset_infos: HashMap<ecash::Id, KeySetInfo>,
        tx_repo: Arc<dyn TransactionRepository>,
        contact_repo: Arc<dyn ContactStoreApi>,
        payment_request_repo: Arc<dyn PaymentRequestStoreApi>,
        pockets: Pockets,
        pocket_factory: Arc<PocketFactory>,
        name: String,
        id: String,
        pub_key: secp256k1::PublicKey,
        clowder_id: secp256k1::PublicKey,
        betas: Vec<(WalletBeta, Arc<dyn ClowderMintConnector>)>,
        client_factory: Arc<ClientFactory>,
        swap_expiry: time::Duration,
        nostr_transport: Arc<dyn TransportApi>,
        nostr_event_channel: NostrEventChannel,
        nostr_repo: Arc<dyn NostrRepository>,
        nostr_consumer: Arc<dyn ConsumerApi>,
        events: EventBus,
    ) -> Arc<RwLock<Self>> {
        let cancel = CancellationToken::new();
        Arc::new_cyclic(|this| {
            RwLock::new(Self {
                this: this.clone(),
                network,
                client,
                mint_keyset_infos: std::sync::Mutex::new(mint_keyset_infos),
                tx_repo,
                contact_repo,
                payment_request_repo,
                pockets,
                pocket_factory,
                swapped_in: std::sync::Mutex::new(BTreeMap::new()),
                name,
                id,
                pub_key,
                current_payments: PreparedPayments::default(),
                payment_request_paid: Arc::new(Notify::new()),
                betas,
                clowder_id,
                client_factory,
                swap_expiry,
                nostr_transport,
                nostr_event_channel,
                nostr_repo,
                nostr_consumer_running: Arc::new(Mutex::new(false)),
                nostr_shutdown: cancel.clone(),
                nostr_consumer,
                nostr_listener: std::sync::Mutex::new(None),
                events,
            })
        })
    }

    fn emit(&self, kind: WalletEventKind) {
        self.events.emit(&self.id, kind);
    }

    fn mint_tx(
        &self,
        id: Uuid,
        qid: Uuid,
        minted: crate::pocket::unit::CheckPendingMintResult,
    ) -> Transaction {
        Transaction {
            id,
            mint_url: to_mint_url(self.client.mint_url()),
            fees: TransactionFees {
                swap: minted.fee, // when minting, we only accrue swap fees
                ..Default::default()
            },
            direction: TransactionDirection::Incoming,
            memo: None,
            status: TransactionStatus::Settled,
            payment_type: PaymentType::OnChain,
            tstamp: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
            unit: CurrencyUnit::Sat,
            ys: minted.ys,
            amount: minted.amount,
            quote_id: Some(qid),
            payment_request_id: None,
            btc_tx_id: None,
            nostr_event_id: None,
            contact_node_id: None,
            linked_txs: vec![],
        }
    }

    async fn store_tx(&self, tx: Transaction) -> Result<Uuid> {
        let kind = match tx.direction {
            TransactionDirection::Incoming => WalletEventKind::PaymentReceived,
            TransactionDirection::Outgoing => WalletEventKind::PaymentSent,
        };
        let (tx_id, is_new) = self.tx_repo.store_tx(tx).await?;
        if is_new {
            self.emit(kind(tx_id));
        }
        self.emit(WalletEventKind::BalanceUpdated);
        Ok(tx_id)
    }

    async fn has_tx(&self, tx_id: Uuid) -> Result<bool> {
        match self.tx_repo.load_tx(tx_id).await {
            Ok(_) => Ok(true),
            Err(bcr_wallet_persistence::error::Error::TransactionNotFound(_)) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    async fn update_status(&self, tx_id: Uuid, status: TransactionStatus) -> Result<bool> {
        let changed = self.tx_repo.update_status(tx_id, status).await? != Some(status);
        if changed {
            self.emit(WalletEventKind::TransactionUpdated(tx_id));
            self.emit(WalletEventKind::BalanceUpdated);
        }
        Ok(changed)
    }

    async fn link_txs(
        &self,
        tx_id: Uuid,
        linked_tx_id: Uuid,
        reason: TransactionLinkReason,
    ) -> Result<()> {
        self.tx_repo.link_txs(tx_id, linked_tx_id, reason).await?;
        self.emit(WalletEventKind::TransactionUpdated(tx_id));
        self.emit(WalletEventKind::TransactionUpdated(linked_tx_id));
        Ok(())
    }

    async fn store_payment_request(&self, req: PaymentRequest) -> Result<()> {
        let kind = match req.direction {
            PaymentRequestDirection::Incoming => WalletEventKind::PaymentRequestReceived,
            PaymentRequestDirection::Outgoing => WalletEventKind::PaymentRequestUpdated,
        };
        let id = req.id;
        self.payment_request_repo.add_payment_request(req).await?;
        self.emit(kind(id));
        Ok(())
    }

    fn emit_payment_request_if_applied(
        &self,
        payment_req_id: Uuid,
        outcome: PaymentRequestTransitionOutcome,
    ) {
        if outcome == PaymentRequestTransitionOutcome::Applied {
            self.emit(WalletEventKind::PaymentRequestUpdated(payment_req_id));
        }
    }

    pub fn nostr_consumer(&self) -> Arc<dyn ConsumerApi> {
        self.nostr_consumer.clone()
    }

    async fn nostr_connect(&self, nostr_consumer: Arc<dyn ConsumerApi>) {
        let wallet_id = self.id.clone();
        let nostr_consumer_running = self.nostr_consumer_running.clone();
        let cancel = self.nostr_shutdown.clone();
        tokio::spawn(async move {
            *nostr_consumer_running.lock().await = false;
            // attempt to start nostr consumer
            loop {
                let mut handle = tokio::select! {
                    _ = cancel.cancelled() => {
                        tracing::info!("Nostr consumer cancelled for {}", wallet_id);
                        break;
                    }

                    result = nostr_consumer.start() => match result {
                        Ok(handle) => handle,
                        Err(e) => {
                            tracing::warn!("Could not start Nostr consumer: {e}");

                            tokio::select! {
                                _ = cancel.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                            }

                            continue;
                        }
                    },
                };

                *nostr_consumer_running.lock().await = true;
                tracing::info!("Nostr transport connected for {}", wallet_id);

                // wait for nostr consumer to fail and restart, or cancel the whole process
                tokio::select! {
                    _ = cancel.cancelled() => {
                        tracing::info!("Nostr consumer cancelled for {}", wallet_id);
                        handle.abort_all();
                        *nostr_consumer_running.lock().await = false;
                        break;
                    }

                    _ = async {
                        while let Some(result) = handle.join_next().await {
                            match result {
                                Ok(()) => {
                                    tracing::info!("Nostr consumer task shutdown with success");
                                }
                                Err(e) if e.is_cancelled() => {
                                    tracing::info!("Nostr consumer task was cancelled");
                                }
                                Err(e) => {
                                    tracing::warn!("Nostr consumer task shutdown with error: {e}");
                                }
                            }
                        }
                    } => {
                        *nostr_consumer_running.lock().await = false;
                        tracing::warn!("Nostr consumer stopped, reconnecting in 5 seconds...");
                    }
                }

                // reconnect or cancel
                tokio::select! {
                    _ = cancel.cancelled() => {
                        tracing::info!("Nostr reconnect cancelled for {}", wallet_id);
                        break;
                    }

                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }

            *nostr_consumer_running.lock().await = false;
        });
    }

    fn listen_nostr(&self, mut nostr_receiver: NostrReceiver) {
        let wallet = self
            .this
            .upgrade()
            .expect("a wallet is only reached through the Arc it was created in");
        let wallet_network = self.network;
        let cancel = CancellationToken::new();
        let cancelled = cancel.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => return nostr_receiver,
                    evt = nostr_receiver.recv() => {
                        let received_evt = match evt {
                            Ok(e) => e,
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                tracing::warn!("listen_nostr channel lagged behind on {wallet_network}");
                                continue;
                            },
                            Err(broadcast::error::RecvError::Closed) => {
                                tracing::warn!("listen_nostr channel closed");
                                return nostr_receiver;
                            },
                        };
                        let wallet_guard = wallet.read().await;
                        wallet_guard.reclaim_live_event(received_evt).await;
                    }
                }
            }
        });
        *self.nostr_listener.lock().unwrap() = Some(NostrListener {
            cancel,
            task,
            channel: self.nostr_event_channel.clone(),
        });
    }

    async fn handle_wallet_event(&self, evt: NostrWalletEvent) -> Result<Option<SyncedItem>> {
        let item = match evt {
            NostrWalletEvent::ContactPaymentRequest {
                sender,
                payload,
                event_id,
            } => {
                if !is_authentic_sender(&payload.sender, &sender, self.network) {
                    tracing::warn!(
                        "Rejected incoming Contact payment request: claimed sender {} is not on this network or not the authenticated Nostr sender {sender}",
                        payload.sender
                    );
                    return Ok(None);
                }
                let pending_incoming_payment_request: PaymentRequest = payload.into();
                let payment_request_id = pending_incoming_payment_request.id;
                let added = <Self as api::WalletApi>::add_payment_request(
                    self,
                    pending_incoming_payment_request,
                )
                .await;
                let is_new = added.is_ok();
                if !matches!(
                    added,
                    Err(Error::Database(
                        bcr_wallet_persistence::error::Error::PaymentRequestAlreadyExists(_)
                    ))
                ) {
                    added.inspect_err(|e| {
                        tracing::error!("Could not store payment request {payment_request_id}: {e}")
                    })?;
                }
                tracing::info!(
                    "Received contact payment request {payment_request_id} from {sender}, event_id: {event_id}"
                );
                is_new.then_some(SyncedItem::PaymentRequest {
                    id: payment_request_id,
                })
            }
            NostrWalletEvent::PaymentRequestAction {
                payload,
                event_id,
                sender,
            } => {
                let payment_request_id = payload.payment_request_id;
                self.apply_remote_payment_request_action(payload, event_id, sender)
                    .await
                    .inspect_err(|e| {
                        tracing::error!(
                            "Could not apply payment request action for {payment_request_id}: {e}"
                        )
                    })?;
                None
            }
            NostrWalletEvent::Cdk18Payment {
                payload, event_id, ..
            } => {
                let amount = payload.proofs.total_amount().unwrap_or(Amount::ZERO);
                let tx_id = <Self as api::WalletApi>::receive_proofs(
                    self,
                    payload.proofs,
                    payload.unit,
                    from_mint_url(&payload.mint),
                    time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                    payload.memo,
                    PaymentType::PaymentRequest,
                    TransactionStatus::Settled,
                    None,
                    None,
                    Some(event_id),
                )
                .await
                .inspect_err(|e| {
                    tracing::error!("Error processing legacy Cdk18 payment for {amount}: {e}")
                })?;
                tracing::info!(
                    "Received legacy Cdk18 payment for {amount} with Transaction ID: {tx_id}"
                );
                Some(SyncedItem::Transaction {
                    id: tx_id,
                    payment_type: PaymentType::PaymentRequest,
                })
            }
            NostrWalletEvent::ContactPayment {
                payload,
                event_id,
                sender,
            } => {
                if !is_authentic_sender(&payload.sender, &sender, self.network) {
                    tracing::warn!(
                        "Rejected incoming Contact payment: claimed sender {} is not on this network or not the authenticated Nostr sender {sender}",
                        payload.sender
                    );
                    return Ok(None);
                }
                let amount = payload.proofs.total_amount().unwrap_or(Amount::ZERO);
                let unit = payload.unit.clone();
                let payment_type = if payload.payment_request_id.is_some() {
                    PaymentType::PaymentRequest
                } else {
                    PaymentType::Contact
                };
                let tx_id = <Self as api::WalletApi>::receive_proofs(
                    self,
                    payload.proofs,
                    payload.unit,
                    from_mint_url(&payload.mint),
                    time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                    payload.memo,
                    payment_type,
                    TransactionStatus::Settled,
                    payload.payment_request_id,
                    Some(payload.sender.clone()),
                    Some(event_id),
                )
                .await
                .inspect_err(|e| {
                    tracing::error!(
                        "Error processing Contact Payment from {} for {amount}: {e}",
                        payload.sender
                    )
                })?;
                if let Some(p_req_id) = payload.payment_request_id {
                    self.settle_outgoing_payment_request(
                        p_req_id,
                        tx_id,
                        amount,
                        &unit,
                        &payload.sender,
                        event_id,
                    )
                    .await;
                }
                tracing::info!(
                    "Received Contact Payment from {} for {amount} with Transaction ID: {tx_id}",
                    payload.sender
                );
                Some(SyncedItem::Transaction {
                    id: tx_id,
                    payment_type,
                })
            }
        };
        Ok(item)
    }

    pub async fn register_push_token(&self, request: DeviceRequest) -> Result<()> {
        Ok(self
            .nostr_transport
            .send_device_request(DeviceMethod::Put, request)
            .await?)
    }

    pub async fn unregister_push_token(&self, request: DeviceRequest) -> Result<()> {
        Ok(self
            .nostr_transport
            .send_device_request(DeviceMethod::Delete, request)
            .await?)
    }

    pub async fn handle_push(&self, event_id: EventId) -> Result<SyncReport> {
        let id = event_id.to_hex();
        self.nostr_repo.record_push_receipt(&id).await?;
        let since = catch_up_since(self.nostr_repo.current_offset().await?);
        let mut run = SyncRun::default();
        let named = self
            .reclaim_due(Some(event_id), &mut run)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("Could not reclaim pushed event {id}, catching up: {e}");
                Vec::new()
            });
        let missed = match self.catch_up(since, &mut run).await {
            Err(e) if named.contains(&event_id) => {
                tracing::warn!("Reclaimed pushed event {id}, catching up failed: {e}");
                run.report.failed_wallets.push(self.id.clone());
                Vec::new()
            }
            missed => missed?,
        };
        if !named.contains(&event_id) && !missed.contains(&event_id) {
            let claim = self.nostr_repo.push_claim(&id).await?;
            if !claim.is_some_and(|c| c.completed_at.is_some()) {
                return Err(Error::PushedEventNotFound(event_id));
            }
        }
        Ok(run.into_report())
    }

    pub async fn shutdown(&self) {
        self.nostr_shutdown.cancel();
        let listener = self.nostr_listener.lock().unwrap().take();
        if let Some(listener) = listener {
            listener.stop().await;
        }
        self.nostr_transport.shutdown().await;
    }

    pub async fn sync_once(&self, run: &mut SyncRun) -> Result<()> {
        let since = catch_up_since(self.nostr_repo.current_offset().await?);
        let due = self.reclaim_due(None, run).await;
        self.catch_up(since, run).await?;
        due.map(drop)
    }

    pub async fn retry_push_reclaims(&self) -> Result<usize> {
        Ok(self.reclaim_due(None, &mut SyncRun::default()).await?.len())
    }

    async fn catch_up(
        &self,
        since: nostr::types::Timestamp,
        run: &mut SyncRun,
    ) -> Result<Vec<EventId>> {
        let Some(missed) = run
            .within(self.nostr_transport.fetch_gift_wraps_since(since))
            .await
        else {
            return Ok(Vec::new());
        };
        let missed = missed?;
        for event in &missed {
            if run.expired() {
                break;
            }
            self.reclaim_gift_wrap(event, run).await?;
        }
        Ok(missed.iter().map(|event| event.id).collect())
    }

    async fn reclaim_due(
        &self,
        pushed: Option<EventId>,
        run: &mut SyncRun,
    ) -> Result<Vec<EventId>> {
        let due: Vec<EventId> = self
            .nostr_repo
            .due_push_retries()
            .await?
            .iter()
            .filter_map(|retry| EventId::parse(retry).ok())
            .collect();
        let ids: Vec<EventId> = due.iter().copied().chain(pushed).collect();
        if ids.is_empty() {
            return Ok(ids);
        }
        let Some(events) = run.within(self.nostr_transport.fetch_gift_wraps(ids)).await else {
            return Ok(Vec::new());
        };
        let events = events?;
        let fetched: Vec<EventId> = events.iter().map(|event| event.id).collect();
        for event in &events {
            if run.expired() {
                return Ok(fetched);
            }
            self.reclaim_gift_wrap(event, run).await?;
        }
        for missing in due.iter().filter(|id| !fetched.contains(id)) {
            if run.expired() {
                break;
            }
            let id = missing.to_hex();
            if let PushClaimState::Claimed(owner) = self.nostr_repo.claim_push_event(&id).await? {
                self.nostr_repo.release_push_claim(&id, owner).await?;
            }
        }
        Ok(fetched)
    }

    async fn reclaim_gift_wrap(
        &self,
        event: &nostr::event::Event,
        run: &mut SyncRun,
    ) -> Result<()> {
        let id = event.id.to_hex();
        let PushClaimState::Claimed(owner) = self.nostr_repo.claim_push_event(&id).await? else {
            return Ok(());
        };
        match self.nostr_transport.decode_gift_wrap(event).await {
            Ok(Some(evt)) => {
                let item = self
                    .reclaim_claimed(&id, owner, Some(event.created_at), evt)
                    .await;
                if let Some(item) = item {
                    run.report.push(event.id, item);
                }
            }
            _ => self.nostr_repo.complete_push_claim(&id, None).await?,
        }
        Ok(())
    }

    async fn reclaim_live_event(&self, evt: NostrWalletEvent) {
        let id = evt.event_id().to_hex();
        match self.nostr_repo.claim_push_event(&id).await {
            Ok(PushClaimState::Claimed(owner)) => {
                self.reclaim_claimed(&id, owner, None, evt).await;
            }
            Ok(_) => {}
            Err(e) => tracing::error!("Could not claim event {id}: {e}"),
        }
    }

    async fn reclaim_claimed(
        &self,
        id: &str,
        owner: Uuid,
        time: Option<nostr::types::Timestamp>,
        evt: NostrWalletEvent,
    ) -> Option<SyncedItem> {
        let renew = || async {
            if let Err(e) = self.nostr_repo.renew_push_claim(id, owner).await {
                tracing::error!("Could not renew push claim {id}: {e}");
            }
        };
        let reclaimed = with_renewal(
            Duration::from_secs(PUSH_CLAIM_RENEW_SECS),
            renew,
            self.handle_wallet_event(evt),
        )
        .await;
        let (item, settled) = match reclaimed {
            Ok(item) => (item, self.nostr_repo.complete_push_claim(id, time).await),
            Err(e) => {
                tracing::warn!("Reclaim of event {id} failed, releasing its claim: {e}");
                (None, self.nostr_repo.release_push_claim(id, owner).await)
            }
        };
        if let Err(e) = settled {
            tracing::error!("Could not settle push claim {id}: {e}");
        }
        item
    }

    async fn settle_outgoing_payment_request(
        &self,
        p_req_id: Uuid,
        tx_id: Uuid,
        amount: Amount,
        unit: &CurrencyUnit,
        sender: &NodeId,
        event_id: EventId,
    ) {
        let req = match self
            .payment_request_repo
            .get_payment_request(p_req_id)
            .await
        {
            Ok(Some(req)) => req,
            Ok(None) => {
                tracing::debug!("Payment for unknown payment request {p_req_id}, tx {tx_id}");
                return;
            }
            Err(e) => {
                tracing::error!("Could not read payment request {p_req_id}: {e}");
                return;
            }
        };
        if req.direction != PaymentRequestDirection::Outgoing {
            tracing::warn!("Payment {tx_id} names payment request {p_req_id} we did not issue");
            return;
        }
        if let PaymentRequestState::Paid { tx_id: paid_by } = req.state {
            tracing::info!("Payment request {p_req_id} already paid by {paid_by}, tx {tx_id}");
            return;
        }
        if let Some(expected) = &req.node_id
            && expected != sender
        {
            tracing::warn!(
                "Payment {tx_id} for request {p_req_id} is from {sender}, not {expected}"
            );
            return;
        }
        if &req.unit != unit || amount < req.amount {
            tracing::warn!(
                "Payment {tx_id} of {amount} {unit} does not cover request {p_req_id} for {} {}",
                req.amount,
                req.unit
            );
            return;
        }
        if let Err(e) = <Self as api::WalletApi>::mark_payment_request_as_paid(
            self,
            p_req_id,
            tx_id,
            sender.clone(),
            PaymentRequestActionOrigin::Remote {
                event_id: event_id.to_string(),
            },
        )
        .await
        {
            tracing::error!("Could not set Payment Request {p_req_id} to paid: {e}");
        }
    }

    pub fn name(&self) -> String {
        self.name.clone()
    }

    pub fn network(&self) -> bitcoin::Network {
        self.network
    }

    async fn swap_exchanged(
        &self,
        pocket: &dyn UnitPocketApi,
        substitute: Arc<dyn ClowderMintConnector>,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        proofs: Vec<Proof>,
        swap_config: SwapConfig,
    ) -> Result<Amount> {
        let ys = proofs
            .iter()
            .map(|p| p.y())
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let infos: HashMap<cashu::Id, KeySetInfo> = keysets_info
            .iter()
            .map(|(id, info)| ((*id).into(), info.clone()))
            .collect();
        let planned = crate::pocket::sum_amounts(prepare_swap(&proofs, &infos)?.into_values())?;
        let e = match pocket
            .receive_proofs(substitute.clone(), keysets_info, proofs, swap_config)
            .await
        {
            Ok((amount, _, commitment)) => {
                if let Some(commitment) = commitment {
                    pocket.delete_swap_commitment(commitment).await;
                }
                return Ok(amount);
            }
            Err(e) => e,
        };
        tracing::error!("Could not swap exchanged proofs at substitute: {e}");
        let expected = ys.len();
        let landed = async {
            let states = substitute
                .post_check_state(cashu::CheckStateRequest { ys })
                .await?;
            if states.len() != expected || states.iter().any(|s| s.state != cashu::State::Spent) {
                return Ok(false);
            }
            pocket
                .restore_local_proofs(keysets_info, substitute)
                .await?;
            Ok::<_, Error>(true)
        }
        .await;
        match landed {
            Ok(true) => Ok(planned),
            Ok(false) => Err(e),
            Err(restore_err) => {
                tracing::error!("Could not recover a lost swap: {restore_err}");
                Err(e)
            }
        }
    }

    /// The header this wallet's proofs are already journaled under, if a migration away from its
    /// alpha was started before
    async fn outage_header(&self) -> Result<Option<MigrationJournalHeader>> {
        for (_, slot) in self.pockets.iter() {
            let journal = slot.journal.load().await?;
            let outage = journal
                .into_values()
                .find(|e| e.header.alpha_id == self.clowder_id);
            if let Some(entry) = outage {
                return Ok(Some(entry.header));
            }
        }
        Ok(None)
    }

    /// Journals the proofs of every pocket under `header`. A rehead covers one pocket at a time,
    /// so an interrupted one leaves entries on another header, which are moved back first.
    async fn journal_outage(
        &self,
        header: &MigrationJournalHeader,
        substitute_kids: &HashSet<ecash::Id>,
    ) -> Result<()> {
        for (_, slot) in self.pockets.iter() {
            let mut stale: Vec<MigrationJournalHeader> = Vec::new();
            for entry in slot.journal.load().await?.into_values() {
                if entry.header.alpha_id == header.alpha_id
                    && &entry.header != header
                    && !stale.contains(&entry.header)
                {
                    stale.push(entry.header);
                }
            }
            for old in stale {
                slot.journal.rehead(old, header.clone()).await?;
            }
            let entries: Vec<_> = slot
                .pocket
                .retain_migratable_proofs(substitute_kids)
                .await?
                .into_iter()
                .map(|y| (y, cashu::SecretKey::generate()))
                .collect();
            if !entries.is_empty() {
                slot.journal.put(header.clone(), entries).await?;
            }
        }
        Ok(())
    }

    /// Holds the proofs of units the substitute does not offer and did not take in the journal,
    /// where `recover_held` finds them.
    async fn hold_back(
        &self,
        header: &MigrationJournalHeader,
        offered: &BTreeSet<CurrencyUnit>,
    ) -> Result<()> {
        for (unit, slot) in self
            .pockets
            .iter()
            .filter(|(unit, _)| !offered.contains(unit))
        {
            let pending: Vec<_> = slot
                .journal
                .load()
                .await?
                .into_iter()
                .filter(|(_, e)| &e.header == header && e.state == MigrationJournalState::Pending)
                .map(|(y, _)| y)
                .collect();
            if pending.is_empty() {
                continue;
            }
            tracing::warn!(
                "Substitute {} did not take {unit}: {} proofs stay behind",
                header.substitute_url,
                pending.len()
            );
            slot.journal
                .update(pending, MigrationJournalState::Held)
                .await?;
        }
        Ok(())
    }

    async fn journaled_under(
        slot: &PocketSlot,
        header: &MigrationJournalHeader,
    ) -> Result<Vec<(cashu::PublicKey, MigrationJournalEntry)>> {
        let mut journal: Vec<_> = slot
            .journal
            .load()
            .await?
            .into_iter()
            .filter(|(_, e)| &e.header == header)
            .collect();
        journal.sort_by_key(|(y, _)| *y);
        Ok(journal)
    }

    /// Exchanges the pending proofs of one pocket's journal, and unlocks those exchanged before
    async fn exchange_journal(
        &self,
        slot: &PocketSlot,
        substitute: &dyn ClowderMintConnector,
        header: &MigrationJournalHeader,
        journal: Vec<(cashu::PublicKey, MigrationJournalEntry)>,
    ) -> Result<JournalExchange> {
        let mut outcome = JournalExchange::default();
        for (y, entry) in journal {
            match entry.state {
                MigrationJournalState::Pending => {}
                MigrationJournalState::Exchanged(beta_proofs) => {
                    outcome.proofs.extend(util::unlock_offline_exchanged(
                        beta_proofs,
                        &[entry.proof.secret],
                        &entry.exchange_key,
                        &header.substitute_clowder_id,
                        0,
                    )?);
                    outcome.ys.push(y);
                    continue;
                }
                MigrationJournalState::Swapped
                | MigrationJournalState::Held
                | MigrationJournalState::Reclaimed(_) => continue,
            }
            match self
                .exchange_journaled(slot, substitute, header, y, entry)
                .await
            {
                Ok(unlocked) => {
                    outcome.proofs.extend(unlocked);
                    outcome.ys.push(y);
                }
                Err(e) => {
                    tracing::error!("Could not exchange proof {y:?} during pocket migration: {e}");
                    outcome.maybe_received |= e.may_have_been_received();
                    outcome.unexchanged += 1;
                }
            }
        }
        Ok(outcome)
    }

    /// The journal header of a migration to `substitute_url`, from the substitute's clowder id
    /// and its evidence that this wallet's alpha is offline
    async fn migration_header(&self, substitute_url: url::Url) -> Result<MigrationJournalHeader> {
        let substitute = (self.client_factory)(substitute_url.clone());
        let substitute_clowder_id = substitute.get_clowder_id().await?;
        let evidence_digest = Self::alpha_evidence(substitute.as_ref(), self.clowder_id).await?;
        Ok(MigrationJournalHeader {
            substitute_url,
            substitute_clowder_id,
            alpha_id: self.clowder_id,
            evidence_digest,
        })
    }

    /// The digest of the substitute's current evidence that this wallet's alpha is offline
    async fn alpha_evidence(
        substitute: &dyn ClowderMintConnector,
        alpha_id: secp256k1::PublicKey,
    ) -> Result<[u8; 32]> {
        substitute
            .get_alpha_offline(alpha_id)
            .await?
            .evidence_digest
            .ok_or_else(|| Error::Swap("alpha not offline at substitute".into()))
    }

    async fn exchange_journaled(
        &self,
        slot: &PocketSlot,
        substitute: &dyn ClowderMintConnector,
        header: &MigrationJournalHeader,
        y: cashu::PublicKey,
        entry: MigrationJournalEntry,
    ) -> Result<Vec<Proof>> {
        let secrets = [entry.proof.secret.clone()];
        let beta_proofs = util::post_offline_exchange(
            substitute,
            header.substitute_clowder_id,
            &header.alpha_id,
            &header.evidence_digest,
            vec![entry.proof],
            &entry.exchange_key,
        )
        .await?;
        let unlocked = util::unlock_offline_exchanged(
            beta_proofs.clone(),
            &secrets,
            &entry.exchange_key,
            &header.substitute_clowder_id,
            0,
        )?;
        slot.journal
            .update(vec![y], MigrationJournalState::Exchanged(beta_proofs))
            .await?;
        Ok(unlocked)
    }

    async fn journaled_tx(
        &self,
        tx: &Transaction,
    ) -> Result<Option<Vec<(cashu::PublicKey, MigrationJournalEntry)>>> {
        let mut entries = self.pockets.get(&tx.unit)?.journal.load().await?;
        let mut journaled: Vec<_> = tx
            .ys
            .iter()
            .filter_map(|y| entries.remove(y).map(|e| (*y, e)))
            .collect();
        if journaled.is_empty() {
            return Ok(None);
        }
        if journaled.len() != tx.ys.len() {
            return Err(Error::PartlyJournaledTransaction(tx.id));
        }
        journaled.sort_by_key(|(y, _)| *y);
        Ok(Some(journaled))
    }

    pub(crate) async fn recover_held(&self) -> Result<()> {
        let mut in_tx = BTreeMap::<CurrencyUnit, HashSet<cashu::PublicKey>>::new();
        for tx in self
            .tx_repo
            .list_txs()
            .await?
            .into_iter()
            .filter(tx_can_be_refreshed)
        {
            in_tx.entry(tx.unit).or_default().extend(tx.ys);
        }
        let empty = HashSet::new();
        let mut first_error = None;
        for (unit, slot) in self.pockets.iter() {
            if let Err(e) = self
                .recover_held_in_slot(&unit, &slot, in_tx.get(&unit).unwrap_or(&empty))
                .await
            {
                tracing::error!("Error recovering held proofs for pocket {unit}: {e}");
                first_error.get_or_insert(e);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    async fn recover_held_in_slot(
        &self,
        unit: &CurrencyUnit,
        slot: &PocketSlot,
        in_tx: &HashSet<cashu::PublicKey>,
    ) -> Result<()> {
        let mut held = Vec::new();
        let mut ys = Vec::new();
        let mut unlocked = Vec::new();

        for (y, entry) in slot.journal.load().await? {
            if &entry.header.substitute_url != self.client.mint_url() || in_tx.contains(&y) {
                continue;
            }
            if entry.state == MigrationJournalState::Held {
                held.push((y, entry));
            } else if let MigrationJournalState::Exchanged(beta_proofs) = entry.state {
                unlocked.extend(util::unlock_offline_exchanged(
                    beta_proofs,
                    &[entry.proof.secret],
                    &entry.exchange_key,
                    &entry.header.substitute_clowder_id,
                    0,
                )?);
                ys.push(y);
            }
        }
        held.sort_by_key(|(y, _)| *y);
        for attempt in 0..2 {
            let mut failed = Vec::new();
            for (y, entry) in held {
                let header = entry.header.clone();
                match self
                    .exchange_journaled(slot, self.client.as_ref(), &header, y, entry)
                    .await
                {
                    Ok(proofs) => {
                        unlocked.extend(proofs);
                        ys.push(y);
                    }
                    Err(e) => {
                        tracing::warn!("Held proof {y:?} not yet recoverable: {e}");
                        if !e.may_have_been_received() {
                            failed.push((y, header));
                        }
                    }
                }
            }
            if failed.is_empty() || attempt == 1 {
                break;
            }
            let mut stale: Vec<MigrationJournalHeader> = Vec::new();
            for (_, header) in &failed {
                if !stale.contains(header) {
                    stale.push(header.clone());
                }
            }
            for header in stale {
                let digest = match Self::alpha_evidence(self.client.as_ref(), header.alpha_id).await
                {
                    Ok(digest) => digest,
                    Err(e) => {
                        tracing::warn!("Alpha evidence unavailable at the substitute: {e}");
                        continue;
                    }
                };
                let fresh = MigrationJournalHeader {
                    evidence_digest: digest,
                    ..header.clone()
                };
                if fresh != header {
                    slot.journal.rehead(header, fresh).await?;
                }
            }
            let journal = slot.journal.load().await?;
            held = failed
                .into_iter()
                .filter_map(|(y, _)| journal.get(&y).map(|e| (y, e.clone())))
                .collect();
        }
        if unlocked.is_empty() {
            return Ok(());
        }
        self.swap_exchanged(
            slot.pocket.as_ref(),
            self.client.clone(),
            &self.get_wallet_mint_keyset_infos().await?,
            unlocked,
            self.swap_config(),
        )
        .await?;
        self.mark_swapped_in(unit, ys, MigrationJournalState::Swapped)
            .await?;
        Ok(())
    }

    pub(crate) async fn mark_swapped_in(
        &self,
        unit: &CurrencyUnit,
        ys: Vec<cashu::PublicKey>,
        state: MigrationJournalState,
    ) -> Result<()> {
        let slot = self.pockets.get(unit)?;
        self.swapped_in
            .lock()
            .unwrap()
            .entry(unit.clone())
            .or_default()
            .extend(ys.iter().copied());
        slot.journal.update(ys.clone(), state).await?;

        let mut swapped_in = self.swapped_in.lock().unwrap();
        if let Some(unit_ys) = swapped_in.get_mut(unit) {
            for y in &ys {
                unit_ys.remove(y);
            }
            if unit_ys.is_empty() {
                swapped_in.remove(unit);
            }
        }

        Ok(())
    }

    async fn reclaim_journaled(
        &self,
        unit: &CurrencyUnit,
        entries: Vec<(cashu::PublicKey, MigrationJournalEntry)>,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    ) -> Result<Amount> {
        let slot = self.pockets.get(unit)?;

        if let Some(amount) = reclaimed_amount(&entries) {
            return Ok(amount);
        }
        let mut unlocked = Vec::new();
        let mut ys = Vec::new();
        for (y, entry) in entries {
            match entry.state {
                MigrationJournalState::Swapped => continue,
                MigrationJournalState::Exchanged(beta_proofs) => {
                    unlocked.extend(util::unlock_offline_exchanged(
                        beta_proofs,
                        &[entry.proof.secret],
                        &entry.exchange_key,
                        &entry.header.substitute_clowder_id,
                        0,
                    )?);
                }
                MigrationJournalState::Pending
                | MigrationJournalState::Held
                | MigrationJournalState::Reclaimed(_) => {
                    let header = entry.header.clone();
                    unlocked.extend(
                        self.exchange_journaled(&slot, self.client.as_ref(), &header, y, entry)
                            .await?,
                    )
                }
            }
            ys.push(y);
        }
        let amount = if unlocked.is_empty() {
            Amount::ZERO
        } else {
            self.swap_exchanged(
                slot.pocket.as_ref(),
                self.client.clone(),
                keysets_info,
                unlocked,
                self.swap_config(),
            )
            .await?
        };
        self.mark_swapped_in(unit, ys, MigrationJournalState::Reclaimed(amount))
            .await?;
        Ok(amount)
    }

    async fn finish_reclaim(
        &self,
        slot: &PocketSlot,
        entries: &[(cashu::PublicKey, MigrationJournalEntry)],
    ) -> Result<()> {
        let ys = entries.iter().map(|(y, _)| *y).collect();
        slot.journal
            .update(ys, MigrationJournalState::Swapped)
            .await?;
        slot.journal.prune_swapped().await?;
        Ok(())
    }

    fn swap_config(&self) -> SwapConfig {
        SwapConfig {
            expiry: self.swap_expiry,
            alpha_pk: self.clowder_id,
            transaction: None,
        }
    }

    pub async fn list_tx_ids(&self) -> Result<Vec<Uuid>> {
        let res = self.tx_repo.list_tx_ids().await?;
        Ok(res)
    }

    pub async fn list_txs(
        &self,
        filters: TransactionFilters,
        sort: TransactionSort,
        limit: usize,
        cursor: Option<TransactionCursor>,
    ) -> Result<ListTransactionsResult> {
        if let Some(ref cursor) = cursor
            && !cursor.matches_sort(sort)
        {
            return Err(Error::SortMismatch);
        }

        let mut res = match sort {
            TransactionSort::TimeAsc | TransactionSort::TimeDesc => {
                let after = match cursor {
                    Some(
                        TransactionCursor::TimeAsc { tstamp, id }
                        | TransactionCursor::TimeDesc { tstamp, id },
                    ) => Some((tstamp, id)),
                    _ => None,
                };
                self.tx_repo
                    .list_txs_by_time(
                        sort == TransactionSort::TimeDesc,
                        after,
                        filters,
                        limit.saturating_add(1),
                    )
                    .await?
            }
            TransactionSort::AmountAsc | TransactionSort::AmountDesc => {
                let mut res = self.tx_repo.list_txs().await?;
                res.retain(|tx| filters.matches_tx(tx));
                if let Some(ref cursor) = cursor {
                    res.retain(|tx| cursor.tx_is_after(tx));
                }
                if sort == TransactionSort::AmountAsc {
                    res.sort_by(|a, b| a.amount.cmp(&b.amount).then_with(|| a.id.cmp(&b.id)));
                } else {
                    res.sort_by(|a, b| b.amount.cmp(&a.amount).then_with(|| b.id.cmp(&a.id)));
                }
                res
            }
        };
        // apply limit
        let has_more = res.len() > limit;
        res.truncate(limit);
        let next_cursor = if has_more {
            res.last().map(|tx| TransactionCursor::from_tx(tx, sort))
        } else {
            None
        };
        let fees_by_month = extract_fees_per_month(&res);
        Ok(ListTransactionsResult {
            txs: res,
            next_cursor,
            fees_by_month,
        })
    }

    // Returns (Option<(clowder_path, intermint_alpha_keyset)>, local_alpha_keyset)
    async fn get_clowder_path_and_keysets_info(
        &self,
        mint_url: url::Url,
    ) -> Result<(
        Option<(ConnectedMintsResponse, HashMap<ecash::Id, KeySetInfo>)>,
        HashMap<ecash::Id, KeySetInfo>,
    )> {
        let local_keysets_info = self.get_wallet_mint_keyset_infos().await?;
        if &mint_url == self.client.mint_url() {
            Ok((None, local_keysets_info))
        } else {
            // Intermint Exchange
            let path = self.client.post_clowder_path(mint_url).await?;
            tracing::debug!(
                "Received intermint proofs path {:?}",
                path.mints
                    .iter()
                    .map(|m| (m.mint.to_string(), m.node_id.to_string()))
                    .collect::<Vec<_>>()
            );
            if path.mints.len() < 2 {
                return Err(Error::InvalidClowderPath);
            }

            let alpha_id = path.mints[0].node_id;
            // The path goes through the substitute Beta if the Alpha origin mint is offline
            let beta_id = path.mints[1].node_id;
            tracing::debug!(
                "Intermint Exchange - Alpha: {alpha_id}, Substitute Beta: {beta_id} at {}",
                path.mints[1].mint
            );
            // In the direct exchange case this is the same as the Wallet's mint
            let substitute_client = self.substitute_client(beta_id, &path.mints[1].mint)?;

            // In the offline case we can only ask the substitute, in the online case we can ask the mint
            // The Beta mint (after Alpha in the path) should have it in any case
            // This can be revised based on some criteria ?
            let alpha_keysets = substitute_client.get_alpha_keysets(alpha_id).await?;

            // The endpoint only returns active keysets
            let intermint_alpha_infos: HashMap<ecash::Id, KeySetInfo> = alpha_keysets
                .iter()
                .map(|keyset| {
                    let unit = keyset
                        .unit
                        .clone()
                        .try_into()
                        .map_err(|_| Error::InvalidCurrencyUnit(keyset.unit.to_string()))?;
                    Ok((
                        keyset.id.into(),
                        ecash::KeySetInfo {
                            id: keyset.id.into(),
                            unit,
                            active: true,
                            input_fee_ppk: keyset.input_fee_ppk,
                            final_expiry: keyset.final_expiry,
                        },
                    ))
                })
                .collect::<Result<_>>()?;
            Ok((Some((path, intermint_alpha_infos)), local_keysets_info))
        }
    }

    fn betas(&self) -> Vec<WalletBeta> {
        self.betas.iter().map(|(beta, _)| beta.clone()).collect()
    }

    fn beta_voters(&self) -> Vec<Arc<dyn ClowderMintConnector>> {
        let mut seen = HashSet::new();
        self.betas
            .iter()
            .filter(|(beta, _)| match beta.clowder_id {
                Some(id) => seen.insert((Some(id), None)),
                None => seen.insert((None, Some(&beta.url))),
            })
            .map(|(_, client)| client.clone())
            .collect()
    }

    async fn beta_majority(
        &self,
        is_vote: impl Fn(&wire_clowder::SimpleAlphaState) -> bool,
    ) -> Result<bool> {
        let voters = self.beta_voters();
        let betas_count = voters.len();
        let clowder_id = self.clowder_id;
        let mut futures = FuturesUnordered::new();
        for beta_client in voters {
            futures.push(async move {
                Ok::<_, Error>(beta_client.get_alpha_status(clowder_id).await?.state)
            });
        }

        let mut count = 0;
        while let Some(status) = futures.next().await {
            if status.is_ok_and(|state| is_vote(&state)) {
                count += 1;
                if count > betas_count / 2 {
                    return Ok(true);
                }
            }
        }
        Ok(count > betas_count / 2)
    }

    fn substitute_client(
        &self,
        beta_id: secp256k1::PublicKey,
        beta_url: &url::Url,
    ) -> Result<Arc<dyn ClowderMintConnector>> {
        if beta_id == self.clowder_id {
            return Ok(self.client.clone());
        }
        self.betas
            .iter()
            .find(|(beta, _)| {
                beta.clowder_id
                    .map_or(&beta.url == beta_url, |id| id == beta_id)
            })
            .map(|(_, client)| client.clone())
            .ok_or(Error::BetaNotFound(beta_id.to_string()))
    }

    fn known_keyset_infos(&self) -> HashMap<ecash::Id, KeySetInfo> {
        self.mint_keyset_infos.lock().unwrap().clone()
    }

    async fn get_wallet_mint_keyset_infos(&self) -> Result<HashMap<ecash::Id, KeySetInfo>> {
        Ok(match self.client.get_mint_keysets().await {
            Ok(infos) => {
                let infos: HashMap<_, _> = infos.into_iter().map(|k| (k.id, k)).collect();
                *self.mint_keyset_infos.lock().unwrap() = infos.clone();
                infos
            }
            Err(e) => {
                let known = self.known_keyset_infos();
                tracing::warn!(
                    "Couldn't fetch mint keysets for wallet mint - falling back to config: {known:?}, {e}"
                );
                known
            }
        })
    }

    /// The unit of calls that do not name one.
    pub fn unit(&self) -> CurrencyUnit {
        self.pockets.default_unit().clone()
    }

    pub fn unit_or_default(&self, unit: Option<CurrencyUnit>) -> CurrencyUnit {
        unit.unwrap_or_else(|| self.unit())
    }

    pub async fn balance(&self) -> Result<WalletBalances> {
        let swapped_in = self.swapped_in.lock().unwrap().clone();
        let mut journaled = BTreeMap::new();

        for (unit, slot) in self.pockets.iter() {
            let entries = slot
                .journal
                .load()
                .await?
                .into_iter()
                .filter(|(y, e)| {
                    !swapped_in.get(&unit).is_some_and(|ys| ys.contains(y))
                        && matches!(
                            e.state,
                            MigrationJournalState::Pending | MigrationJournalState::Exchanged(_)
                        )
                })
                .map(|(_, e)| e)
                .collect::<Vec<_>>();
            journaled.insert(unit.clone(), entries);
        }

        let known = self.known_keyset_infos();
        match self.balances_with(&journaled, &known).await {
            Ok(balances) => Ok(balances),
            Err(_) => {
                let keysets_info = self.get_wallet_mint_keyset_infos().await?;
                let offered = held_units(self.pockets.default_unit(), &keysets_info);
                journaled.retain(|unit, _| offered.contains(unit));
                self.balances_with(&journaled, &keysets_info).await
            }
        }
    }

    async fn balances_with(
        &self,
        journaled: &BTreeMap<CurrencyUnit, Vec<MigrationJournalEntry>>,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    ) -> Result<WalletBalances> {
        let mut by_unit = BTreeMap::new();

        for (unit, entries) in journaled {
            let slot = self.pockets.get(unit)?;
            let balance = self.balance_with(&slot, entries, keysets_info).await?;
            by_unit.insert(unit.clone(), balance);
        }

        Ok(WalletBalances::new(self.unit(), by_unit))
    }

    async fn balance_with(
        &self,
        slot: &PocketSlot,
        journaled: &[MigrationJournalEntry],
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    ) -> Result<WalletBalance> {
        let known = |proof: &Proof| keysets_info.contains_key(&proof.keyset_id.into());
        let proofs: Vec<&Proof> = journaled
            .iter()
            .flat_map(|e| match &e.state {
                MigrationJournalState::Exchanged(exchanged) if exchanged.iter().all(known) => {
                    exchanged.iter().collect()
                }
                _ => vec![&e.proof],
            })
            .collect();
        let journaled = crate::pocket::balance_of(proofs.iter().copied(), keysets_info)?;
        let balance = slot.pocket.balance(keysets_info).await?;
        let debit = add_amounts(balance.debit, journaled.debit)?;
        let credit = add_amounts(balance.credit, journaled.credit)?;
        Ok(WalletBalance {
            debit,
            credit,
            total: add_amounts(debit, credit)?,
        })
    }

    pub async fn restore_local_proofs(&self) -> Result<RestoreSummary> {
        let keysets_info = self.get_wallet_mint_keyset_infos().await?;
        let mut summary = RestoreSummary::default();
        for (_, slot) in self.pockets.iter() {
            summary += slot
                .pocket
                .restore_local_proofs(&keysets_info, self.client.clone())
                .await?;
        }
        if summary.restored > 0 {
            self.emit(WalletEventKind::BalanceUpdated);
        }
        Ok(summary)
    }

    pub async fn load_tx(&self, tx_id: Uuid) -> Result<Transaction> {
        let tx = self.tx_repo.load_tx(tx_id).await?;
        Ok(tx)
    }

    pub async fn edit_tx_memo(&self, tx_id: Uuid, new_memo: Option<String>) -> Result<()> {
        let previous = self.tx_repo.update_memo(tx_id, new_memo.clone()).await?;
        if previous != new_memo {
            self.emit(WalletEventKind::TransactionUpdated(tx_id));
        }
        Ok(())
    }

    // Fetches the transaction with the given ID from the database and, if it's in a pending state
    // it attempts to get the current state from the mint and, if it's spent, changes it to spent
    // Returns whether the transaction has been updated
    pub async fn refresh_tx(&self, tx_id: Uuid) -> Result<bool> {
        let mut updated = false;
        let tx = self.tx_repo.load_tx(tx_id).await?;
        if !util::tx_can_be_refreshed(&tx) || self.journaled_tx(&tx).await?.is_some() {
            return Ok(updated);
        }
        let request = cashu::CheckStateRequest { ys: tx.ys.clone() };
        let response = self.client.post_check_state(request).await?;
        let is_any_spent = response
            .iter()
            .any(|s| matches!(s.state, cashu::State::Spent));
        if is_any_spent {
            self.update_status(tx_id, TransactionStatus::Settled)
                .await?;
            updated = true;
        }
        Ok(updated)
    }

    pub async fn refresh_txs(&self) -> Result<usize> {
        let mut journals = BTreeMap::new();
        let mut first_error = None;

        for (unit, slot) in self.pockets.iter() {
            match slot.journal.load().await {
                Ok(journal) => {
                    journals.insert(unit.clone(), journal);
                }
                Err(e) => {
                    tracing::error!("Error loading migration journal for {unit}: {e}");
                    first_error.get_or_insert(Error::from(e));
                }
            }
        }

        let mut candidates = Vec::new();
        for tx in self.tx_repo.list_txs().await? {
            if !tx_can_be_refreshed(&tx) || tx.ys.is_empty() {
                continue;
            }
            let Some(journal) = journals.get(&tx.unit) else {
                tracing::warn!(
                    "Skipping refresh of tx {}: no available journal for {}",
                    tx.id,
                    tx.unit
                );
                continue;
            };
            let journaled = tx.ys.iter().filter(|y| journal.contains_key(y)).count();

            if journaled == tx.ys.len() {
                continue;
            }
            if journaled > 0 {
                tracing::error!("Error refreshing tx {}: partly journaled", tx.id);
                continue;
            }
            candidates.push(tx);
        }

        let ys: Vec<cashu::PublicKey> = candidates
            .iter()
            .flat_map(|tx| tx.ys.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut spent = HashSet::new();
        for chunk in ys.chunks(CHECK_STATE_CHUNK) {
            let request = cashu::CheckStateRequest { ys: chunk.to_vec() };
            match self.client.post_check_state(request).await {
                Ok(states) => spent.extend(
                    states
                        .into_iter()
                        .filter(|s| matches!(s.state, cashu::State::Spent))
                        .map(|s| s.y)
                        .filter(|y| chunk.binary_search(y).is_ok()),
                ),
                Err(e) => tracing::error!("Error checking state of {} proofs: {e}", chunk.len()),
            }
        }

        let mut updated = 0;
        for tx in candidates
            .iter()
            .filter(|tx| tx.ys.iter().any(|y| spent.contains(y)))
        {
            match self.update_status(tx.id, TransactionStatus::Settled).await {
                Ok(settled) => updated += usize::from(settled),
                Err(e) => tracing::error!("Error refreshing tx {}: {e}", tx.id),
            }
        }
        first_error.map_or(Ok(updated), Err)
    }

    pub async fn recover_pending_stale_proofs(&self) -> Result<BTreeMap<CurrencyUnit, Amount>> {
        let infos = self.get_wallet_mint_keyset_infos().await?;

        // collect ys for pending transactions, so we don't recover proofs from open transactions
        let mut pending_txs_ys = BTreeMap::<CurrencyUnit, Vec<cashu::PublicKey>>::new();
        for tx in self
            .tx_repo
            .list_txs()
            .await?
            .into_iter()
            .filter(tx_can_be_refreshed)
        {
            pending_txs_ys.entry(tx.unit).or_default().extend(tx.ys);
        }

        let mut recovered = BTreeMap::new();
        let mut first_error = None;
        for (unit, slot) in self.pockets.iter() {
            // iterate by pocket and unit
            let pending_ys = pending_txs_ys
                .get(&unit)
                .map(Vec::as_slice)
                .unwrap_or_default();
            match slot
                .pocket
                .recover_pending_stale_proofs(
                    pending_ys,
                    &infos,
                    self.client.clone(),
                    self.swap_config(),
                )
                .await
            {
                Ok(amount) => {
                    if amount != Amount::ZERO {
                        tracing::info!("Recovered pending stale proofs: {amount} {unit}");
                    }
                    recovered.insert(unit.clone(), amount);
                }
                Err(e) => {
                    tracing::error!("Error recovering stale proofs for pocket {unit}: {e}");
                    first_error.get_or_insert(e);
                }
            }
        }

        first_error.map_or(Ok(recovered), Err)
    }

    pub async fn retry_nostr_messages(&self) -> Result<usize> {
        let retried = self.nostr_transport.retry_messages().await?;
        Ok(retried)
    }

    pub async fn clean_up_spent_proofs(&self) -> Result<usize> {
        let mut cleaned_up = 0;
        let mut first_error = None;

        for (unit, slot) in self.pockets.iter() {
            match slot.pocket.clean_up_spent_proofs(self.client.clone()).await {
                Ok(count) => cleaned_up += count,
                Err(e) => {
                    tracing::error!("Error cleaning up spent proofs for pocket {unit}: {e}");
                    first_error.get_or_insert(e);
                }
            }
        }

        first_error.map_or(Ok(cleaned_up), Err)
    }

    pub async fn reclaim_foreign_mint_proofs(&self) -> Result<BTreeMap<CurrencyUnit, Amount>> {
        // if our mint is offline, we can't reclaim
        if self.is_wallet_mint_offline().await? {
            tracing::warn!(
                "Attempting to reclaim foreign mint proofs, but wallet mint is offline - trying again on the next run."
            );
            return Ok(BTreeMap::new());
        }
        // we treat all foreign mint proofs the same - it's possible we have foreign mint proofs from our own mint in case we migrated
        let mut all_mints = self.client.get_clowder_betas().await?;
        all_mints.push(ClowderBeta {
            clowder_id: self.clowder_id,
            url: self.client.mint_url().to_owned(),
        });

        let mut reclaimed = BTreeMap::new();
        let mut first_error = None;
        for (unit, slot) in self.pockets.iter() {
            match self
                .reclaim_foreign_mint_proofs_in_slot(&unit, &slot, all_mints.clone())
                .await
            {
                Ok(amount) => {
                    reclaimed.insert(unit.clone(), amount);
                }
                Err(e) => {
                    tracing::error!("Error reclaiming foreign mint proofs for pocket {unit}: {e}");
                    first_error.get_or_insert(e);
                }
            }
        }

        first_error.map_or(Ok(reclaimed), Err)
    }

    async fn reclaim_foreign_mint_proofs_in_slot(
        &self,
        unit: &CurrencyUnit,
        slot: &PocketSlot,
        mut all_mints: Vec<ClowderBeta>,
    ) -> Result<Amount> {
        // get foreign mint proofs and collect by clowder id
        let foreign_mint_proofs = slot.pocket.fetch_foreign_mint_proofs().await?;
        // an exchange refund's alpha may be several hops away, so it is not necessarily one of
        // our own clowder's betas: add it from the proof's own reason instead
        let mut known_clowder_ids: HashSet<secp256k1::PublicKey> =
            all_mints.iter().map(|m| m.clowder_id).collect();
        for fmp in foreign_mint_proofs.iter() {
            if let ForeignMintProofReason::ExchangeRefund { alpha_url } = &fmp.reason
                && known_clowder_ids.insert(fmp.clowder_id)
            {
                all_mints.push(ClowderBeta {
                    clowder_id: fmp.clowder_id,
                    url: alpha_url.clone(),
                });
            }
        }
        let fmps_by_clowder_id: HashMap<secp256k1::PublicKey, Vec<ForeignMintProof>> =
            foreign_mint_proofs
                .into_iter()
                .fold(HashMap::new(), |mut map, item| {
                    map.entry(item.clowder_id).or_default().push(item);
                    map
                });

        let mut reclaimed = Amount::ZERO;

        // create tokens and attempt to reclaim
        // if it's from our own mint, create a token and swap it to be safe
        // if it's from another mint, create a token and do an intermint swap
        for mint in all_mints.iter() {
            if let Some(fmps) = fmps_by_clowder_id.get(&mint.clowder_id)
                && !fmps.is_empty()
            {
                let mint_client = if &mint.url == self.client.mint_url() {
                    self.client.clone()
                } else {
                    (self.client_factory)(mint.url.clone())
                };
                let ys: Vec<cashu::PublicKey> = fmps
                    .iter()
                    .map(|fmp| fmp.proof.y().expect("proof has valid y"))
                    .collect();
                let states = match mint_client
                    .post_check_state(cashu::CheckStateRequest { ys: ys.clone() })
                    .await
                {
                    Ok(states) => states,
                    Err(e) => {
                        tracing::error!(
                            "Could not check state of foreign mint proofs from mint {}: {e}",
                            mint.url
                        );
                        continue;
                    }
                };
                let states: HashMap<cashu::PublicKey, cashu::State> =
                    states.into_iter().map(|s| (s.y, s.state)).collect();
                let spent_ys: Vec<cashu::PublicKey> = ys
                    .iter()
                    .filter(|y| states.get(y) == Some(&cashu::State::Spent))
                    .copied()
                    .collect();
                if !spent_ys.is_empty() {
                    tracing::info!(
                        "Dropping {} spent foreign mint proofs from mint {}",
                        spent_ys.len(),
                        mint.url
                    );
                    slot.pocket
                        .delete_foreign_mint_proofs(mint.clowder_id, spent_ys)
                        .await;
                }

                let (unspent_ys, proofs): (Vec<cashu::PublicKey>, Vec<Proof>) = ys
                    .into_iter()
                    .zip(fmps)
                    .filter(|(y, _)| states.get(y) == Some(&cashu::State::Unspent))
                    .map(|(y, fmp)| (y, fmp.proof.clone()))
                    .unzip();
                if proofs.is_empty() {
                    continue;
                }
                let amount = proofs.total_amount()?;
                match self
                    .reclaim_foreign_proofs(unit, mint, proofs.clone())
                    .await
                {
                    Ok(tx_id) => {
                        tracing::info!(
                            "Reclaimed {amount} from foreign mint proofs from {}, tx_id: {tx_id}",
                            mint.url
                        );
                        reclaimed = add_amounts(reclaimed, amount)?;
                        // if everything went well, delete the foreign mint proofs
                        slot.pocket
                            .delete_foreign_mint_proofs(mint.clowder_id, unspent_ys)
                            .await;
                    }
                    Err(e) => {
                        tracing::error!(
                            "Could not reclaim foreign mint proofs from mint {}: {e}",
                            mint.url
                        );
                        let one_by_one = self
                            .reclaim_foreign_proofs_one_by_one(unit, slot, mint, unspent_ys, proofs)
                            .await;
                        reclaimed = add_amounts(reclaimed, one_by_one)?;
                    }
                }
            }
        }
        Ok(reclaimed)
    }

    async fn reclaim_foreign_proofs(
        &self,
        unit: &CurrencyUnit,
        mint: &ClowderBeta,
        proofs: Vec<Proof>,
    ) -> Result<Uuid> {
        let token = Token::BitcrV5(
            BitcrTokenV5::new(
                NodeId::new(mint.clowder_id, self.network()),
                unit.clone(),
                proofs
                    .into_iter()
                    .map(ecash::Proof::try_from)
                    .collect::<ecash::Result<_>>()?,
            )
            .with_mint_url(to_mint_url(&mint.url).to_string())
            .with_memo(format!("Reclaimed Foreign Mint Funds from {}", mint.url)),
        );
        self.receive_token(
            token,
            time::OffsetDateTime::now_utc().unix_timestamp() as u64,
        )
        .await
    }

    async fn reclaim_foreign_proofs_one_by_one(
        &self,
        unit: &CurrencyUnit,
        slot: &PocketSlot,
        mint: &ClowderBeta,
        ys: Vec<cashu::PublicKey>,
        proofs: Vec<Proof>,
    ) -> Amount {
        if proofs.len() < 2 {
            return Amount::ZERO;
        }
        let mut reclaimed = Amount::ZERO;
        let mut rejected = Vec::new();
        for (y, proof) in ys.into_iter().zip(proofs) {
            let amount = proof.amount;
            match self.reclaim_foreign_proofs(unit, mint, vec![proof]).await {
                Ok(_) => {
                    reclaimed += amount;
                    slot.pocket
                        .delete_foreign_mint_proofs(mint.clowder_id, vec![y])
                        .await;
                }
                Err(e) if e.is_mint_rejection() => rejected.push(y),
                Err(e) => tracing::error!(
                    "Could not reclaim foreign mint proof {y} from mint {}: {e}",
                    mint.url
                ),
            }
        }
        if reclaimed > Amount::ZERO && !rejected.is_empty() {
            tracing::warn!(
                "Dropping {} foreign mint proofs mint {} rejected",
                rejected.len(),
                mint.url
            );
            slot.pocket
                .delete_foreign_mint_proofs(mint.clowder_id, rejected)
                .await;
        }
        reclaimed
    }

    /// Check that the transaction can be reclaimed, then
    /// * Create a new transaction with state `Canceled`
    /// * Set the initial transaction to `Settled`
    /// * Link the two transactions with reason `Reclaim`
    pub async fn reclaim_tx(&self, tx_id: Uuid) -> Result<Amount> {
        let infos = self.get_wallet_mint_keyset_infos().await?;
        self.refresh_tx(tx_id).await?;

        let tx = self.load_tx(tx_id).await?;
        let slot = self.pockets.get(&tx.unit)?;
        let journaled = self.journaled_tx(&tx).await?;

        if tx.status == TransactionStatus::Settled
            && let Some(entries) = &journaled
            && let Some(amount) = reclaimed_amount(entries)
        {
            if amount != Amount::ZERO {
                self.record_reclaim(&tx, amount).await?;
            }
            self.finish_reclaim(&slot, entries).await?;
            return Ok(amount);
        }

        // Only Outgoing and Pending transactions can be reclaimed
        if !util::tx_can_be_refreshed(&tx) {
            return Err(Error::TransactionCantBeReclaimed(tx_id));
        }

        // Only Outgoing and Pending transactions can be reclaimed
        if !util::tx_can_be_refreshed(&tx) {
            return Err(Error::TransactionCantBeReclaimed(tx_id));
        }

        // Reclaim proofs
        tracing::debug!("Reclaim Debit Transaction {tx_id}");
        let amount = match journaled.clone() {
            Some(entries) => {
                let migrated = entries
                    .iter()
                    .all(|(_, e)| &e.header.substitute_url == self.client.mint_url());
                if !migrated || tx.payment_type == PaymentType::OnChain {
                    return Err(Error::TransactionCantBeReclaimed(tx_id));
                }
                self.reclaim_journaled(&tx.unit, entries, &infos).await?
            }
            None => {
                slot.pocket
                    .reclaim_proofs(&tx.ys, &infos, self.client.clone(), self.swap_config())
                    .await?
            }
        };

        if amount != Amount::ZERO {
            self.emit(WalletEventKind::BalanceUpdated);
        }

        // If amount is zero - this means the transaction was already claimed - we set the transaction to Settled
        if amount == Amount::ZERO {
            self.update_status(tx_id, TransactionStatus::Settled)
                .await?;
        } else {
            self.record_reclaim(&tx, amount).await?;
        }
        if let Some(entries) = &journaled {
            self.finish_reclaim(&slot, entries).await?;
        }

        Ok(amount)
    }

    async fn record_reclaim(&self, tx: &Transaction, amount: Amount) -> Result<()> {
        let fee = if tx.amount > amount {
            tx.amount - amount
        } else {
            Amount::ZERO
        };
        let reclaim_txid = derived_tx_id(tx.id.as_bytes(), b"reclaim");
        if !self.has_tx(reclaim_txid).await? {
            let reclaim_tx = Transaction {
                id: reclaim_txid,
                mint_url: tx.mint_url.clone(),
                direction: TransactionDirection::Incoming, // incoming, since we're getting back the funds
                fees: TransactionFees {
                    swap: fee,
                    ..Default::default()
                },
                amount: tx.amount,
                memo: tx.memo.clone(),
                tstamp: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                unit: tx.unit.clone(),
                payment_type: tx.payment_type,
                status: TransactionStatus::Canceled, // canceled, since it's the reclaim tx
                ys: tx.ys.clone(),
                quote_id: tx.quote_id,
                contact_node_id: tx.contact_node_id.clone(),
                payment_request_id: tx.payment_request_id,
                nostr_event_id: tx.nostr_event_id,
                btc_tx_id: tx.btc_tx_id,
                linked_txs: vec![],
            };
            self.tx_repo.store_tx(reclaim_tx).await?;
        }
        self.update_status(tx.id, TransactionStatus::Settled)
            .await?;
        self.link_txs(tx.id, reclaim_txid, TransactionLinkReason::Reclaim)
            .await?;
        Ok(())
    }

    fn beta_provider(&self) -> Result<Arc<dyn crate::pocket::BetaProvider>> {
        let betas = self.betas.iter().map(|(_, cl)| cl.clone()).collect();
        let provider = crate::pocket::RandomBetaProvider::new(betas, self.clowder_id)?;
        Ok(Arc::new(provider))
    }

    /// An exchange locks the proofs, so a sender naming the wrong unit is refused before it
    async fn check_foreign_unit(
        &self,
        proofs: &[cashu::Proof],
        unit: &CurrencyUnit,
        mint: &url::Url,
        active_infos: &HashMap<ecash::Id, KeySetInfo>,
    ) -> Result<()> {
        if proofs.is_empty() {
            return Err(Error::EmptyToken(mint.to_string()));
        }
        let kids: HashSet<ecash::Id> = proofs.iter().map(|p| p.keyset_id.into()).collect();
        for kid in kids {
            let issued: CurrencyUnit = match active_infos.get(&kid) {
                Some(info) => info.unit.into(),
                // only the issuing mint serves its inactive keysets
                None => {
                    let keyset: cashu::KeySet = (self.client_factory)(mint.clone())
                        .get_mint_keyset(kid)
                        .await?
                        .into();
                    if ecash::Id::from(keyset.id) != kid || keyset.verify_id().is_err() {
                        return Err(Error::UnknownKeysetId(kid));
                    }
                    keyset.unit
                }
            };
            if &issued != unit {
                return Err(Error::InvalidCurrencyUnit(issued.to_string()));
            }
        }
        Ok(())
    }

    async fn _receive_proofs(
        &self,
        local_alpha_keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        proofs: Vec<cashu::Proof>,
        unit: CurrencyUnit,
        mint: url::Url,
        intermint_infos: Option<(ConnectedMintsResponse, HashMap<ecash::Id, KeySetInfo>)>,
        tstamp: u64,
        memo: Option<String>,
        payment_type: PaymentType,
        status: TransactionStatus,
        payment_request_id: Option<Uuid>,
        contact_node_id: Option<NodeId>,
        nostr_event_id: Option<EventId>,
    ) -> Result<Uuid> {
        let tx_id = match nostr_event_id {
            Some(event_id) => {
                let id = derived_tx_id(event_id.as_bytes(), b"receive");
                if self.has_tx(id).await? {
                    return Ok(id);
                }
                id
            }
            None => {
                let mut ys = Vec::with_capacity(proofs.len());
                for proof in &proofs {
                    ys.push(proof.y()?.to_bytes());
                }
                ys.sort_unstable();
                derived_tx_id(&ys.concat(), b"receive")
            }
        };
        let offered = match &intermint_infos {
            Some((_, alpha_keysets_info)) => {
                self.check_foreign_unit(&proofs, &unit, &mint, alpha_keysets_info)
                    .await?;
                true
            }
            None => offered_units(local_alpha_keysets_info).contains(&unit),
        };
        let slot = if offered {
            self.pockets.get_or_open(&unit, || {
                (self.pocket_factory)(&unit, self.beta_provider()?)
            })?
        } else {
            self.pockets.get(&unit)?
        };
        let initial_amount = proofs.total_amount()?;
        let mut proofs = proofs;

        let mut is_intermint = false;
        let mut exchange_hash_lock = None;
        if &mint != self.client.mint_url() {
            is_intermint = true;
            if let Some((clowder_path, _)) = intermint_infos {
                let alpha_id = clowder_path.mints[0].node_id;
                let alpha_client = (self.client_factory)(mint.clone());
                let substitute_beta_id = clowder_path.mints[1].node_id;

                // In the direct exchange case this is the same as the Wallet's mint
                let substitute_client =
                    self.substitute_client(substitute_beta_id, &clowder_path.mints[1].mint)?;
                tracing::debug!("Using substitute {substitute_beta_id}");

                // check if alpha is offline
                let alpha_offline = substitute_client.get_alpha_offline(alpha_id).await?;
                if !alpha_offline.offline {
                    tracing::debug!("Online exchange from {}", mint.to_string());
                    (proofs, exchange_hash_lock) = self
                        .online_exchange(
                            &slot,
                            proofs,
                            mint,
                            alpha_client,
                            clowder_path.mints,
                            tstamp,
                        )
                        .await?;
                } else {
                    tracing::debug!("Offline exchange from {}", mint.to_string());
                    let substitute_clowder_id = substitute_client.get_clowder_id().await?;
                    let evidence_digest = alpha_offline
                        .evidence_digest
                        .ok_or_else(|| Error::Swap("alpha not offline at substitute".into()))?;
                    let substitute_proofs = self
                        .offline_exchange(
                            &slot,
                            substitute_client.as_ref(),
                            proofs,
                            substitute_clowder_id,
                            alpha_id,
                            evidence_digest,
                        )
                        .await?;

                    // Alpha proofs -> Substitute Beta proofs is done, so we only need the path from
                    // Substitute Beta to the Wallet Mint
                    tracing::debug!("Got substitute proofs - online exchange to own mint next");
                    let path = clowder_path.mints[1..].to_vec();
                    (proofs, exchange_hash_lock) = self
                        .online_exchange(
                            &slot,
                            substitute_proofs,
                            clowder_path.mints[1].mint.clone(),
                            substitute_client.clone(),
                            path,
                            tstamp,
                        )
                        .await?;
                }
            } else {
                // different mint, but no clowder-path set
                return Err(Error::InterMintButNoClowderPath);
            };
        }

        // refresh keyset infos if it was intermint, since it could have changed in-between (added new keyset)
        let alpha_keysets_info = if is_intermint {
            &self.get_wallet_mint_keyset_infos().await?
        } else {
            local_alpha_keysets_info
        };

        let tx = Transaction {
            id: tx_id,
            mint_url: to_mint_url(self.client.mint_url()),
            direction: TransactionDirection::Incoming,
            fees: TransactionFees::default(),
            amount: initial_amount,
            memo,
            tstamp,
            unit,
            payment_type,
            status,
            ys: vec![],
            quote_id: None,
            contact_node_id,
            payment_request_id,
            nostr_event_id,
            btc_tx_id: None,
            linked_txs: vec![],
        };
        let (stored_amount, ys, commitment) = slot
            .pocket
            .receive_proofs(
                self.client.clone(),
                alpha_keysets_info,
                proofs,
                SwapConfig {
                    transaction: Some(tx.clone()),
                    ..self.swap_config()
                },
            )
            .await?;
        if let Some(hash_lock) = exchange_hash_lock
            && let Err(e) = slot.pocket.delete_exchange_record(hash_lock).await
        {
            tracing::warn!("Could not delete exchange record after storing its proofs: {e}");
        }
        let txid = self
            .store_tx(crate::pocket::received(tx, ys, stored_amount))
            .await?;
        if let Some(commitment) = commitment {
            slot.pocket.delete_swap_commitment(commitment).await;
        }
        Ok(txid)
    }

    async fn offline_exchange(
        &self,
        slot: &PocketSlot,
        substitute_client: &dyn ClowderMintConnector,
        proofs: Vec<Proof>,
        substitute_clowder_id: secp256k1::PublicKey,
        alpha_id: secp256k1::PublicKey,
        evidence_digest: [u8; 32],
    ) -> Result<Vec<Proof>> {
        // P2PK secret
        let wallet_pk = slot.pocket.exchange_key(&proofs)?;

        let secrets: Vec<_> = proofs.iter().map(|p| p.secret.clone()).collect();
        let beta_proofs = util::post_offline_exchange(
            substitute_client,
            substitute_clowder_id,
            &alpha_id,
            &evidence_digest,
            proofs,
            &wallet_pk,
        )
        .await?;
        util::unlock_offline_exchanged(
            beta_proofs,
            &secrets,
            &wallet_pk,
            &substitute_clowder_id,
            crate::config::LOCK_REDUCTION_SECONDS_PER_HOP,
        )
    }

    /// Exchanges alpha proofs for proofs of the wallet's mint along `path`.
    /// Returns them with the hash lock of the exchange record, to delete once they are stored.
    pub async fn online_exchange(
        &self,
        slot: &PocketSlot,
        alpha_proofs: Vec<cashu::Proof>,
        alpha_url: url::Url,
        alpha_client: Arc<dyn ClowderMintConnector>,
        path: Vec<ConnectedMintResponse>,
        tstamp: u64,
    ) -> Result<(Vec<Proof>, Option<Sha256>)> {
        tracing::debug!(alpha_url=?alpha_url, "intermint exchange from ");
        // Already proofs on our mint
        if &alpha_url == self.client.mint_url() {
            tracing::debug!("not intermint exchanging proofs, since they're already on our mint");
            return Ok((alpha_proofs, None));
        }

        // Ephemeral P2PK secret
        let wallet_pk = cashu::SecretKey::generate();

        // Require all intermediate mints to sign
        // Exclude alpha origin from p2pk lock as it doesn't need to sign its own eCash
        tracing::debug!(
            "Intermint proofs path {:?}",
            path.iter()
                .map(|m| (m.mint.to_string(), m.node_id.to_string()))
                .collect::<Vec<_>>()
        );

        let key_locks: Vec<secp256k1::PublicKey> = path.iter().skip(1).map(|m| m.node_id).collect();
        tracing::debug!(
            "Key locks {}",
            key_locks
                .iter()
                .map(|k| k.to_string())
                .collect::<Vec<String>>()
                .join(",")
        );

        let preimage_key = cashu::SecretKey::generate();
        let preimage = preimage_key.to_secret_hex();
        let hash_lock = Sha256::hash(&preimage_key.to_secret_bytes());

        let alpha_betas = alpha_client.get_clowder_betas().await?;
        let alpha_beta_clients: Vec<_> = alpha_betas
            .iter()
            .filter(|b| b.clowder_id != path[0].node_id)
            .map(|b| (self.client_factory)(b.url.clone()))
            .collect();
        let alpha_beta = Arc::new(crate::pocket::RandomBetaProvider::new(
            alpha_beta_clients,
            path[0].node_id,
        )?);
        let lock = util::prepare_htlc_lock(
            tstamp,
            alpha_client.as_ref(),
            &alpha_proofs,
            hash_lock,
            key_locks,
            *wallet_pk.public_key(),
        )
        .await?;
        let record = bcr_wallet_persistence::ExchangeRecord {
            hash_lock,
            refund_secret: *wallet_pk,
            alpha_inputs: alpha_proofs,
            premints: lock.premints,
            alpha_url,
            alpha_clowder_id: path[0].node_id,
            locktime: lock.lock_time,
            locked_proofs: None,
        };
        let locked_alpha_proofs = slot
            .pocket
            .lock_exchange(
                record,
                lock.keysets,
                alpha_client,
                SwapConfig {
                    alpha_pk: path[0].node_id,
                    ..self.swap_config()
                },
                alpha_beta,
            )
            .await?;

        let mut exchange_path: Vec<secp256k1::PublicKey> = path.iter().map(|m| m.node_id).collect();
        // Include wallet pubkey as last to be p2pk
        exchange_path.push(*wallet_pk.public_key());

        // Multiple attempts as beta might not immediately have the signatures recorded
        let mut beta_proofs = {
            let mut attempts = 0;
            loop {
                attempts += 1;
                match self
                    .client
                    .post_online_exchange(locked_alpha_proofs.clone(), exchange_path.clone())
                    .await
                {
                    Ok(proofs) => break Ok(proofs),
                    Err(err) if attempts < crate::config::MAX_INTERMINT_ATTEMPTS => {
                        tracing::warn!("Failed to exchange HTLC proofs: {}", err);
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                    Err(err) => {
                        tracing::error!(
                            "Failed to exchange HTLC proofs after max attempts: {}",
                            err
                        );
                        break Err(Error::MaxExchangeAttempts);
                    }
                }
            }
        }?;

        for p in beta_proofs.iter_mut() {
            htlc::sign_htlc(p, &preimage, &wallet_pk)?;
        }
        tracing::debug!("Returning same mint proofs");
        Ok((beta_proofs, Some(hash_lock)))
    }

    pub async fn refund_expired_exchanges(&self, tstamp: u64) -> Result<usize> {
        let mut refunded = 0;
        let mut first_error = None;

        for (unit, slot) in self.pockets.iter() {
            match slot
                .pocket
                .refund_expired_exchanges(tstamp, self.client_factory.as_ref())
                .await
            {
                Ok(count) => refunded += count,
                Err(e) => {
                    tracing::error!("Error refunding expired exchanges for pocket {unit}: {e}");
                    first_error.get_or_insert(e);
                }
            }
        }

        first_error.map_or(Ok(refunded), Err)
    }

    async fn beta_url(&self, node_id: &NodeId) -> Result<url::Url> {
        let network = self.network();
        if let Some((beta, _)) = self.betas.iter().find(|(b, _)| {
            b.clowder_id
                .is_some_and(|id| NodeId::new(id, network) == *node_id)
        }) {
            return Ok(beta.url.clone());
        }
        self.client
            .get_clowder_betas()
            .await?
            .into_iter()
            .find(|cb| NodeId::new(cb.clowder_id, network) == *node_id)
            .map(|cb| cb.url)
            .ok_or(Error::BetaNotFound(node_id.to_string()))
    }

    pub async fn receive_token(&self, token: Token, tstamp: u64) -> Result<Uuid> {
        let token_teaser = token.to_string().chars().take(20).collect::<String>();
        let Some(unit) = token.unit() else {
            return Err(Error::InvalidToken(token_teaser));
        };
        let token_mint_url = match token {
            Token::BitcrV4(ref bitcr_token_v4) => from_mint_url(&bitcr_token_v4.mint_url),
            Token::BitcrV5(ref bitcr_token_v5) => {
                if bitcr_token_v5.mint_id.network() != self.network() {
                    return Err(Error::InvalidNetwork(
                        self.network(),
                        bitcr_token_v5.mint_id.network(),
                    ));
                }

                let clowder_node_id = bitcr_token_v5.mint_id.clone();
                if clowder_node_id == self.clowder_node_id() {
                    self.mint_url()
                } else {
                    match bitcr_token_v5
                        .mint_url
                        .as_deref()
                        .and_then(|mint_url| url::Url::parse(mint_url).ok())
                    {
                        Some(mint_url) => mint_url,
                        None => self.beta_url(&clowder_node_id).await?,
                    }
                }
            }
        };
        let (intermint_infos, keysets_info) = self
            .get_clowder_path_and_keysets_info(token_mint_url.clone())
            .await?;

        let is_same_mint = &token_mint_url == self.client.mint_url();

        let proofs = if is_same_mint {
            if !offered_units(&keysets_info).contains(&unit) {
                self.pockets.get(&unit)?;
            }
            let keysets: Vec<bcr_common::ecash::KeySetInfo> =
                keysets_info.values().map(|ks| ks.to_owned()).collect();
            token.proofs(&keysets)?
        } else if let Some((_, ref intermint_alpha_infos)) = intermint_infos {
            let keysets: Vec<bcr_common::ecash::KeySetInfo> = intermint_alpha_infos
                .values()
                .map(|ks| ks.to_owned())
                .collect();
            token.proofs(&keysets)?
        } else {
            // different mint, but no clowder-path set
            return Err(Error::InterMintButNoClowderPath);
        };

        if proofs.is_empty() {
            return Err(Error::EmptyToken(token_teaser));
        }

        tracing::debug!("import token");
        self._receive_proofs(
            &keysets_info,
            proofs.into_iter().map(|p| p.into()).collect(),
            unit,
            token_mint_url,
            intermint_infos,
            tstamp,
            token.memo().clone(),
            PaymentType::Token,
            TransactionStatus::Settled,
            None,
            None,
            None,
        )
        .await
    }

    async fn pay_to_node_id(
        &self,
        node_id: &NodeId,
        relays: Vec<RelayUrl>,
        proofs: Vec<cashu::Proof>,
        payment_request_id: Option<Uuid>,
        mut partial_tx: Transaction,
    ) -> Result<Uuid> {
        let payload = ContactPaymentPayload {
            payment_request_id,
            sender: self.node_id(),
            proofs,
            memo: partial_tx.memo.clone(),
            unit: partial_tx.unit.clone(),
            mint: to_mint_url(self.client.mint_url()),
            created_at: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
        };
        let event: EventEnvelope =
            bcr_wallet_core::event::Event::new_contact_payment(payload).try_into()?;
        let payload = base58::encode(&borsh::to_vec(&event)?);
        let event_id = self
            .send_payment_via_nostr(node_id, relays, payload)
            .await?;
        partial_tx.nostr_event_id = Some(event_id);
        let txid = self.store_tx(partial_tx).await?;
        Ok(txid)
    }

    async fn send_payment_via_nostr(
        &self,
        node_id: &NodeId,
        relays: Vec<RelayUrl>,
        payload: String,
    ) -> Result<EventId> {
        let target = Nip19Profile::new(node_id.npub(), relays)
            .to_bech32()
            .map_err(|_| Error::Unsupported(node_id.to_string()))?;
        match self
            .nostr_transport
            .send_private_msg(target.clone(), payload.clone())
            .await
        {
            Ok(event_id) => Ok(event_id),
            Err(bcr_wallet_transport::error::Error::NostrSendPrivateMsg(event_id)) => {
                tracing::error!("Failed to send private message to {node_id}, queuing for retry");
                self.nostr_transport
                    .queue_retry_message(Some(target), payload)
                    .await?;
                Ok(event_id)
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn send_payment_request(
        &self,
        node_id: NodeId,
        relays: Vec<RelayUrl>,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
        deadline: Option<u64>,
    ) -> Result<Uuid> {
        self.pockets.get(&unit)?;
        let payload = ContactPaymentRequestPayload::new(
            self.node_id(),
            amount,
            unit.clone(),
            description.clone(),
            deadline,
            to_mint_url(self.client.mint_url()),
        );
        let created_at = payload.created_at;
        let payment_req_id = payload.id;
        let event: EventEnvelope =
            bcr_wallet_core::event::Event::new_contact_payment_request(payload).try_into()?;
        let payload = base58::encode(&borsh::to_vec(&event)?);
        let event_id = self
            .send_payment_via_nostr(&node_id, relays, payload)
            .await?;
        tracing::info!("Sent payment request {payment_req_id} with nostr event_id {event_id}");
        let outgoing_payment_request = PaymentRequest {
            id: payment_req_id,
            node_id: Some(node_id),
            amount,
            unit,
            description,
            deadline,
            created_at,
            state: PaymentRequestState::Pending,
            direction: PaymentRequestDirection::Outgoing,
            history: Vec::new(),
            tombstone: false,
        };

        self.store_payment_request(outgoing_payment_request).await?;
        Ok(payment_req_id)
    }

    pub(crate) async fn handle_payment_request_event(
        &self,
        event: bcr_wallet_transport::NostrWalletEvent,
    ) -> Option<Uuid> {
        match event {
            bcr_wallet_transport::NostrWalletEvent::ContactPaymentRequest {
                event_id,
                payload,
                sender,
            } => {
                if !is_authentic_sender(&payload.sender, &sender, self.network()) {
                    tracing::warn!(
                        "Rejected incoming Contact payment request: claimed sender {} is not on this network or not the authenticated Nostr sender {sender}",
                        payload.sender
                    );
                    return None;
                }
                tracing::info!(
                    "Received contact payment request {} from {sender}, event_id: {event_id}",
                    payload.id
                );
                let pending_incoming_payment_request: PaymentRequest = payload.into();
                let payment_request_id = pending_incoming_payment_request.id;
                match <Self as api::WalletApi>::add_payment_request(
                    self,
                    pending_incoming_payment_request,
                )
                .await
                {
                    Ok(_) => Some(payment_request_id),
                    Err(Error::Database(
                        bcr_wallet_persistence::error::Error::PaymentRequestAlreadyExists(_),
                    )) => {
                        // already had it - either sent again, or already processed - sending it either way and the caller can choose to ignore it
                        Some(payment_request_id)
                    }
                    Err(e) => {
                        tracing::error!("Could not store payment request: {e}");
                        None
                    }
                }
            }
            bcr_wallet_transport::NostrWalletEvent::PaymentRequestAction {
                event_id,
                payload,
                sender,
            } => {
                let payment_request_id = payload.payment_request_id;
                match self
                    .apply_remote_payment_request_action(payload, event_id, sender)
                    .await
                {
                    Ok(true) => Some(payment_request_id),
                    Ok(false) => None,
                    Err(e) => {
                        tracing::error!(
                            "Could not apply payment request action for {payment_request_id}: {e}"
                        );
                        None
                    }
                }
            }
            _ => None,
        }
    }

    pub(crate) async fn resolve_payment_request(
        &self,
        payment_req_id: Uuid,
        action: PaymentRequestActionKind,
    ) -> Result<()> {
        let (target_state, direction) = action.actor_transition();
        let Some(req) = self
            .payment_request_repo
            .get_payment_request(payment_req_id)
            .await?
        else {
            return Err(Error::PaymentRequestNotFound(payment_req_id));
        };
        if req.direction != direction {
            return Err(Error::PaymentRequestInWrongState(payment_req_id));
        }
        let payload =
            PaymentRequestActionPayload::new(payment_req_id, action, self.node_id(), None);
        let outcome = self
            .payment_request_repo
            .apply_payment_request_transition(
                payment_req_id,
                PaymentRequestTransition {
                    target_state,
                    actor: Some(payload.actor.clone()),
                    at: payload.acted_at,
                    origin: PaymentRequestActionOrigin::Local,
                    reason: None,
                },
            )
            .await?;
        if outcome != PaymentRequestTransitionOutcome::Applied {
            return Err(Error::PaymentRequestInWrongState(payment_req_id));
        }
        self.emit_payment_request_if_applied(payment_req_id, outcome);
        if let Some(node_id) = &req.node_id {
            self.send_payment_request_action(node_id, payload).await;
        }
        Ok(())
    }

    async fn send_payment_request_action(
        &self,
        node_id: &NodeId,
        payload: PaymentRequestActionPayload,
    ) {
        let payment_req_id = payload.payment_request_id;
        let relays = self.resolve_relays_for_node(node_id).await;
        let (target, message) = match Self::encode_payment_request_action(node_id, relays, payload)
        {
            Ok(encoded) => encoded,
            Err(e) => {
                tracing::error!(
                    "Could not encode payment request action for {payment_req_id}: {e}"
                );
                return;
            }
        };
        match self
            .nostr_transport
            .send_private_msg(target.clone(), message.clone())
            .await
        {
            Ok(event_id) => {
                tracing::info!(
                    "Sent payment request action for {payment_req_id} with nostr event_id {event_id}"
                );
            }
            Err(e) => {
                tracing::error!("Failed to send payment request action, queuing for retry: {e}");
                if let Err(e) = self
                    .nostr_transport
                    .queue_retry_message(Some(target), message)
                    .await
                {
                    tracing::error!("Failed to queue payment request action retry: {e}");
                }
            }
        }
    }

    fn encode_payment_request_action(
        node_id: &NodeId,
        relays: Vec<RelayUrl>,
        payload: PaymentRequestActionPayload,
    ) -> Result<(String, String)> {
        let target = Nip19Profile::new(node_id.npub(), relays)
            .to_bech32()
            .map_err(|_| Error::Unsupported(node_id.to_string()))?;
        let event: EventEnvelope =
            bcr_wallet_core::event::Event::new_payment_request_action(payload).try_into()?;
        Ok((target, base58::encode(&borsh::to_vec(&event)?)))
    }

    pub(crate) async fn apply_remote_payment_request_action(
        &self,
        payload: PaymentRequestActionPayload,
        event_id: EventId,
        sender: nostr::key::PublicKey,
    ) -> Result<bool> {
        let payment_req_id = payload.payment_request_id;
        if !is_authentic_sender(&payload.actor, &sender, self.network()) {
            tracing::warn!(
                "Rejected payment request action for {payment_req_id}: claimed actor {} is not on this network or not the authenticated Nostr sender {sender}",
                payload.actor
            );
            return Ok(false);
        }
        let (target_state, actor_direction) = payload.action.actor_transition();
        let outcome = self
            .payment_request_repo
            .apply_remote_payment_request_transition(
                payment_req_id,
                payload.actor.clone(),
                actor_direction.opposite(),
                PaymentRequestTransition {
                    target_state,
                    actor: Some(payload.actor),
                    at: payload.acted_at,
                    origin: PaymentRequestActionOrigin::Remote {
                        event_id: event_id.to_string(),
                    },
                    reason: payload.reason,
                },
            )
            .await?;
        tracing::info!("Applied remote payment request action for {payment_req_id}: {outcome:?}");
        let applied = outcome.is_some();
        if let Some(outcome) = outcome {
            self.emit_payment_request_if_applied(payment_req_id, outcome);
        }
        Ok(applied)
    }

    async fn resolve_relays_for_node(&self, node_id: &NodeId) -> Vec<RelayUrl> {
        let mut known_relays = self.nostr_transport.relays().to_owned();
        if let Ok(contacts) = self
            .contact_repo
            .get_contacts_by_node_id(node_id.clone())
            .await
        {
            for contact in contacts {
                for relay in contact.nostr_relays {
                    if !known_relays.contains(&relay) {
                        known_relays.push(relay);
                    }
                }
            }
        }

        self.fetch_nostr_relays(node_id.npub(), known_relays).await
    }

    pub async fn dev_mode_detailed_balance(&self) -> Result<Vec<WalletDetailedBalanceEntry>> {
        let keysets_info = self.get_wallet_mint_keyset_infos().await?;

        let offered = held_units(self.pockets.default_unit(), &keysets_info);

        let mut res = Vec::new();
        for (unit, slot) in self
            .pockets
            .iter()
            .filter(|(unit, _)| offered.contains(unit))
        {
            let detailed_balance = slot.pocket.dev_mode_detailed_balance(&keysets_info).await?;
            for (kid, (final_expiry, amount)) in detailed_balance.into_iter() {
                res.push(WalletDetailedBalanceEntry {
                    kid,
                    unit: unit.clone(),
                    final_expiry,
                    amount,
                })
            }
        }

        // sort by unit, then by final expiry descending, with no final expiry at the end
        res.sort_by_key(|e| {
            (
                e.unit.clone(),
                e.final_expiry.is_none(),
                std::cmp::Reverse(e.final_expiry.unwrap_or(0)),
            )
        });

        Ok(res)
    }

    // refresh relays for a given contact and update if necessary
    async fn refresh_contact_relays(&self, contact_id: &Uuid) {
        let Ok(Some(existing_contact)) = self.contact_repo.get_contact(contact_id.to_owned()).await
        else {
            return;
        };

        let Some(node_id) = existing_contact.node_id else {
            return;
        };

        let existing_relays = existing_contact.nostr_relays;
        let relays = self
            .fetch_nostr_relays(node_id.npub(), existing_relays.clone())
            .await;
        if relays != existing_relays
            && let Err(e) = self
                .contact_repo
                .edit_contact_relays(contact_id.to_owned(), relays)
                .await
        {
            tracing::warn!("Could not update relays for contact {node_id}: {e}");
        }
    }

    async fn prepare_pay_node_id(
        &self,
        slot: &PocketSlot,
        node_id: NodeId,
        amount: Amount,
        payment_request_id: Option<Uuid>,
        memo: Option<String>,
    ) -> Result<PaymentSummary> {
        let infos = self.get_wallet_mint_keyset_infos().await?;

        let s_summary = slot.pocket.prepare_send(amount, &infos).await?;
        let mut summary = PaymentSummary::from(s_summary);
        summary.ptype = if payment_request_id.is_some() {
            PaymentType::PaymentRequest
        } else {
            PaymentType::Contact
        };
        let pref = PayReference {
            request_id: summary.request_id,
            unit: summary.unit.clone(),
            fees: summary.fees,
            ptype: WalletPaymentType::PaymentRequest {
                node_id,
                payment_request_id,
            },
            memo,
        };
        self.current_payments.insert(pref.request_id, pref);
        Ok(summary)
    }
}

fn reclaimed_amount(entries: &[(cashu::PublicKey, MigrationJournalEntry)]) -> Option<Amount> {
    entries.iter().find_map(|(_, e)| match e.state {
        MigrationJournalState::Reclaimed(amount) => Some(amount),
        _ => None,
    })
}

#[derive(Default)]
pub struct SyncRun {
    deadline: Option<tokio::time::Instant>,
    report: SyncReport,
}

impl SyncRun {
    pub fn until(deadline: tokio::time::Instant) -> Self {
        Self {
            deadline: Some(deadline),
            report: SyncReport::default(),
        }
    }

    pub fn into_report(self) -> SyncReport {
        self.report
    }

    fn expired(&mut self) -> bool {
        let expired = self
            .deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline);
        self.report.timed_out |= expired;
        expired
    }

    async fn within<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        let out = within(self.deadline, work).await;
        self.report.timed_out |= out.is_none();
        out
    }
}

pub(crate) async fn within<T>(
    deadline: Option<tokio::time::Instant>,
    work: impl Future<Output = T>,
) -> Option<T> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, work).await.ok(),
        None => Some(work.await),
    }
}

async fn with_renewal<T, F: Future<Output = ()>>(
    period: Duration,
    renew: impl Fn() -> F,
    work: impl Future<Output = T>,
) -> T {
    tokio::pin!(work);
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    loop {
        tokio::select! {
            out = &mut work => return out,
            _ = ticker.tick() => renew().await,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
