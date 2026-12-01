use crate::{
    ClientApi, ConsumerApi, NostrEventChannel, NostrWalletEvent, SortOrder, SyncReport,
    TransportApi,
    error::{Error, Result},
    push::{DeviceMethod, DeviceRequest, push_url, relay_host_url, sign_device_request},
};
use async_trait::async_trait;
use bcr_common::{cashu::nut18 as cdk18, cdk_common::bitcoin::base58};
use bcr_wallet_core::event::{
    ContactPaymentPayload, ContactPaymentRequestPayload, EventEnvelope, PaymentRequestActionPayload,
};
use bcr_wallet_persistence::{NostrEventOffset, NostrQueuedMessage, NostrRepository};
use bitcoin::secp256k1::Keypair;
use futures::StreamExt;
use nostr::{
    event::{Event, EventId, FinalizeEvent, Kind},
    filter::Filter,
    key::{Keys, PublicKey},
    nips::{
        nip17::PrivateDirectMessageBuilder,
        nip19::{FromBech32, Nip19Profile, ToBech32},
        nip59::UnwrappedGift,
        nip65::{RelayList, RelayMetadata, extract_relay_list},
    },
    types::{RelayUrl, Timestamp},
};
use nostr_sdk::{
    authenticator::SignerAuthenticator,
    client::{Client as NostrClient, ClientNotification, ReqTarget, SendEventOutput},
    relay::RelayStatus,
};
use std::{
    collections::{BTreeSet, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::task::JoinSet;

#[derive(Debug, Clone)]
pub struct Client {
    client: NostrClient,
    relays: Vec<RelayUrl>,
    signer: Keys,
    connected: Arc<AtomicBool>,
    default_timeout: Duration,
}

impl Client {
    pub async fn new(keypair: &Keypair, relays: Vec<RelayUrl>) -> Result<Self> {
        let signer = Keys::new(
            nostr::key::SecretKey::from_slice(&keypair.secret_key().secret_bytes())
                .expect("valid secret key"),
        );

        let default_timeout = Duration::from_secs(1);
        let client = NostrClient::builder()
            .authenticator(SignerAuthenticator::new(signer.clone()))
            .build();

        for nostr_relay in relays.iter() {
            client.add_relay(nostr_relay).await?;
        }

        Ok(Self {
            client,
            relays,
            signer,
            connected: Arc::new(AtomicBool::new(false)),
            default_timeout,
        })
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    async fn client(&self) -> Result<&NostrClient> {
        if !self.is_connected() {
            self.connect().await?;
        }
        Ok(&self.client)
    }

    async fn subscribe(&self, subscription: Filter) -> Result<()> {
        self.client()
            .await?
            .subscribe(subscription)
            .await
            .map_err(|e| {
                tracing::error!("Failed to subscribe to Nostr events: {e}");
                Error::Network("Failed to subscribe to Nostr events".to_string())
            })?;
        Ok(())
    }

    fn signer(&self) -> Keys {
        self.signer.clone()
    }

    fn push_timeout(&self) -> Duration {
        self.default_timeout * 10
    }

    async fn update_relays(&self, target_relays: HashSet<RelayUrl>) -> Result<()> {
        let client = &self.client;

        // Get current relays
        let current_relays: HashSet<RelayUrl> = client.relays().await.keys().cloned().collect();

        // Add new relays
        for relay in target_relays.iter() {
            if !current_relays.contains(relay) {
                match client.add_relay(relay).await {
                    Ok(_) => tracing::debug!("Added relay: {}", relay),
                    Err(e) => tracing::warn!("Failed to add relay {}: {}", relay, e),
                }
            }
        }

        Ok(())
    }

    async fn fetch_events(
        &self,
        filter: Filter,
        order: Option<SortOrder>,
        relays: Option<Vec<RelayUrl>>,
    ) -> Result<Vec<Event>> {
        self.fetch_events_within(filter, order, relays, self.default_timeout)
            .await
    }

    async fn fetch_events_within(
        &self,
        filter: Filter,
        order: Option<SortOrder>,
        relays: Option<Vec<RelayUrl>>,
        timeout: Duration,
    ) -> Result<Vec<Event>> {
        if let Some(ref r) = relays {
            // refresh relays to match target set
            self.update_relays(r.iter().cloned().collect()).await?;
        }

        let relays = match relays {
            Some(relays) => relays,
            None => self.relays.clone(),
        };

        let target = ReqTarget::manual(
            relays
                .into_iter()
                .map(|relay| (relay, vec![filter.clone()])),
        );

        let events = self
            .client()
            .await?
            .fetch_events(target)
            .timeout(timeout)
            .await
            .map_err(|e| {
                tracing::error!("Failed to fetch Nostr events: {e}");
                Error::Network("Failed to fetch Nostr events".to_string())
            })?;
        let mut events = events.into_iter().collect::<Vec<Event>>();
        if Some(SortOrder::Asc) == order {
            events.reverse();
        }
        Ok(events)
    }

    async fn fetch_relay_list(
        &self,
        npub: PublicKey,
        relays: Vec<RelayUrl>,
    ) -> Result<Vec<RelayUrl>> {
        let filter = Filter::new().author(npub).kind(Kind::RelayList).limit(1);
        let events = self.fetch_events(filter, None, Some(relays)).await?;
        Ok(events
            .first()
            .map(|e| {
                extract_relay_list(e)
                    .map(|(relay_url, _metadata)| relay_url)
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn publish_relay_list(&self, relays: Vec<RelayUrl>) -> Result<()> {
        let signer = self.signer.clone();
        let relay_list: Vec<(RelayUrl, Option<RelayMetadata>)> =
            relays.into_iter().map(|r| (r, None)).collect();

        let event = RelayList::new(relay_list).finalize(&signer).map_err(|e| {
            tracing::error!("Failed to sign relay list event: {e}");
            Error::Crypto("Failed to sign relay list event".to_string())
        })?;

        let output = self.client().await?.send_event(&event).await.map_err(|e| {
            tracing::error!("Failed to send relay list with Nostr client: {e}");
            Error::Network("Failed to send relay list with Nostr client".to_string())
        })?;
        check_send_output(output, "publish_relay_list")
    }

    async fn sync_relay_list(&self, relays: Vec<RelayUrl>) -> Result<()> {
        let signer = self.signer.clone();
        let fetched_relays = self
            .fetch_relay_list(signer.public_key(), relays.clone())
            .await?;
        let mut merged: BTreeSet<RelayUrl> = relays.into_iter().collect();
        merged.extend(fetched_relays);

        self.publish_relay_list(merged.into_iter().collect())
            .await?;
        Ok(())
    }
}

#[async_trait]
impl ClientApi for Client {
    async fn connect(&self) -> Result<()> {
        if self
            .connected
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            self.client.connect().await;

            let self_clone = self.clone();
            tokio::spawn(async move {
                if let Err(e) = self_clone.sync_relay_list(self_clone.relays.clone()).await {
                    tracing::error!(
                        "Failed to publish relay list for {}: {}",
                        self_clone.signer.public_key(),
                        e
                    );
                }
            });
        }

        Ok(())
    }
}

#[derive(Clone)]
pub struct Transport {
    client: Arc<Client>,
    nostr_store: Arc<dyn NostrRepository>,
}

impl Transport {
    const MAX_RETRIES: i32 = 5;
    pub fn new(client: Arc<Client>, nostr_store: Arc<dyn NostrRepository>) -> Self {
        Self {
            client,
            nostr_store,
        }
    }
}

#[async_trait]
impl TransportApi for Transport {
    async fn send_private_msg(&self, target: String, payload: String) -> Result<EventId> {
        let receiver = Nip19Profile::from_bech32(&target)?;

        let signer = self.client.signer();

        let event = PrivateDirectMessageBuilder::new(receiver.public_key, payload)
            .finalize(&signer)
            .map_err(|e| {
                tracing::error!("Failed to create NIP-17 event: {e}");
                Error::Nostr(e)
            })?;

        let relays = receiver.relays;

        if !relays.is_empty() {
            // refresh relays to match target set
            self.client
                .update_relays(relays.iter().cloned().collect())
                .await?;
            let output = self
                .client
                .client
                .send_event(&event)
                .to(relays)
                .await
                .map_err(|e| {
                    tracing::error!("send_private_msg failed: {e}");
                    Error::NostrSendPrivateMsg(event.id)
                })?;
            check_send_output(output, "send_private_msg")?;
        } else {
            let output = self.client.client.send_event(&event).await.map_err(|e| {
                tracing::error!("send_private_msg failed: {e}");
                Error::NostrSendPrivateMsg(event.id)
            })?;
            check_send_output(output, "send_private_msg")?;
        }
        Ok(event.id)
    }

    async fn shutdown(&self) {
        self.client.client.shutdown().await;
    }

    fn relays(&self) -> &[RelayUrl] {
        &self.client.relays
    }

    async fn has_connected_relays(&self) -> bool {
        self.client
            .client
            .relays()
            .await
            .values()
            .any(|relay| relay.status() == RelayStatus::Connected)
    }

    async fn queue_retry_message(&self, recipient: Option<String>, payload: String) -> Result<()> {
        let receiver = match recipient {
            Some(ref r) => Nip19Profile::from_bech32(r)?.public_key.to_string(),
            None => "public broadcast".to_string(),
        };
        let queue_msg = NostrQueuedMessage {
            id: uuid::Uuid::new_v4().to_string(),
            recipient,
            payload,
        };
        self.nostr_store
            .add_retry_message(queue_msg, Self::MAX_RETRIES)
            .await?;
        tracing::debug!("Queued Nostr retry message; triggering immediate retry for {receiver}");

        let self_clone = self.clone();
        tokio::spawn(async move {
            if let Err(e) = self_clone.retry_messages().await {
                tracing::error!("Failed to process Nostr retry queue after enqueue: {e}");
            }
        });
        Ok(())
    }

    async fn retry_messages(&self) -> Result<usize> {
        let mut failed_ids: Vec<String> = vec![];
        let mut retried = 0;
        while let Ok(Some(queued_message)) = self
            .nostr_store
            .get_retry_messages(1)
            .await
            .map(|r| r.first().cloned())
        {
            let result: Result<()> = match &queued_message.recipient {
                Some(target) => {
                    if !is_private_payload(&queued_message.payload) {
                        tracing::error!("Failed to parse private retry payload");
                        failed_ids.push(queued_message.id.clone());
                        continue;
                    }

                    match self
                        .send_private_msg(target.to_owned(), queued_message.payload)
                        .await
                    {
                        Ok(_) => Ok(()),
                        Err(e) => Err(e),
                    }
                }
                None => Ok(()), // currently, we only send private events
            };

            match result {
                Ok(()) => {
                    tracing::info!("Successfully sent retry message {}", queued_message.id);
                    if let Err(e) = self.nostr_store.succeed_retry(&queued_message.id).await {
                        tracing::error!("Failed to mark retry message as sent: {e}");
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to send retry message: {e}");
                    failed_ids.push(queued_message.id.clone());
                }
            }
            retried += 1;
        }

        for failed in failed_ids {
            if let Err(e) = self.nostr_store.fail_retry(&failed).await {
                tracing::error!("Failed to store failed retry attempt: {e}");
            }
        }
        Ok(retried)
    }

    async fn fetch_relay_list(
        &self,
        npub: PublicKey,
        relays: Vec<RelayUrl>,
    ) -> Result<Vec<RelayUrl>> {
        self.client.fetch_relay_list(npub, relays).await
    }

    async fn fetch_gift_wraps(&self, ids: Vec<EventId>) -> Result<Vec<Event>> {
        let filter = Filter::new().ids(ids).kind(Kind::GiftWrap);
        self.client
            .fetch_events_within(filter, None, None, self.client.push_timeout())
            .await
    }

    async fn fetch_gift_wraps_since(&self, since: Timestamp) -> Result<Vec<Event>> {
        let filter = Filter::new()
            .kind(Kind::GiftWrap)
            .pubkey(self.client.signer().public_key())
            .since(since);
        self.client
            .fetch_events_within(
                filter,
                Some(SortOrder::Asc),
                None,
                self.client.push_timeout(),
            )
            .await
    }

    async fn decode_gift_wrap(&self, event: &Event) -> Result<Option<NostrWalletEvent>> {
        decode_nip17_direct_message(event, &self.client.signer()).await
    }

    async fn send_device_request(
        &self,
        method: DeviceMethod,
        request: DeviceRequest,
    ) -> Result<()> {
        if self.client.relays.is_empty() {
            return Err(Error::Network("no relay configured".to_string()));
        }
        let results = futures::future::join_all(
            self.client
                .relays
                .iter()
                .map(|relay| self.send_device_request_to(relay, method, &request)),
        )
        .await;
        let mut accepted = false;
        let mut last_error = None;
        for (relay, result) in self.client.relays.iter().zip(results) {
            match result {
                Ok(()) => accepted = true,
                Err(e) => {
                    tracing::warn!("Push {} at {relay} failed: {e}", method.as_str());
                    last_error = Some(e);
                }
            }
        }
        match last_error {
            Some(e) if !accepted || method == DeviceMethod::Delete => Err(e),
            _ => Ok(()),
        }
    }
}

impl Transport {
    async fn send_device_request_to(
        &self,
        relay: &RelayUrl,
        method: DeviceMethod,
        request: &DeviceRequest,
    ) -> Result<()> {
        let host_url = relay_host_url(relay)
            .ok_or_else(|| Error::Network(format!("invalid relay url {relay}")))?;
        let signed = sign_device_request(
            &self.client.signer(),
            &host_url,
            method,
            request,
            Timestamp::now(),
        )?;
        let url = push_url(&host_url)
            .ok_or_else(|| Error::Network(format!("invalid relay url {relay}")))?;
        let response = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::Network(format!("push registration failed: {e}")))?
            .request(
                reqwest::Method::from_bytes(method.as_str().as_bytes()).expect("valid http method"),
                url,
            )
            .header(reqwest::header::AUTHORIZATION, signed.authorization)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(signed.body)
            .timeout(self.client.push_timeout())
            .send()
            .await
            .map_err(|e| Error::Network(format!("push registration failed: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::Network(format!(
                "push registration rejected with status {status}"
            )));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct Consumer {
    client: Arc<Client>,
    nostr_store: Arc<dyn NostrRepository>,
    event_channel: NostrEventChannel,
}

impl Consumer {
    pub fn new(
        client: Arc<Client>,
        nostr_store: Arc<dyn NostrRepository>,
        event_channel: NostrEventChannel,
    ) -> Self {
        Self {
            client,
            nostr_store,
            event_channel,
        }
    }
}

#[async_trait]
impl ConsumerApi for Consumer {
    async fn start(&self) -> Result<JoinSet<()>> {
        let client = self.client.clone();
        let mut tasks = JoinSet::new();

        if !client.is_connected()
            && let Err(e) = client.connect().await
        {
            tracing::error!("Failed to connect Nostr client: {e}");
        }

        let mut earliest_offset = Timestamp::now();
        let offset = get_offset(&self.nostr_store).await;
        if offset != Timestamp::zero() && offset < earliest_offset {
            earliest_offset = offset;
        }

        // create notifications channel before subscriptions so we don't drop events in-between
        let mut notifications = client.client.notifications();

        let nostr_filter = nostr::filter::Filter::new()
            .kind(nostr::event::Kind::GiftWrap)
            .pubkey(client.signer.public_key());

        client.subscribe(nostr_filter).await.map_err(|e| {
            tracing::error!("Failed to subscribe to Nostr public events: {e}");
            Error::Network("Failed to subscribe to Nostr public events".to_string())
        })?;

        let offset_store_clone = self.nostr_store.clone();
        let signer = Arc::new(self.client.signer());
        let event_channel = self.event_channel.clone();
        tasks.spawn(async move {
            let result: Result<()> = async {
                while let Some(note) = notifications.next().await {
                    let offset_store = offset_store_clone.clone();
                    let signer = signer.clone();
                    let event_channel = event_channel.clone();

                    let ClientNotification::Event { event, .. } = note else {
                        continue;
                    };

                    if !should_process(event.clone(), &offset_store, earliest_offset).await {
                        continue;
                    }
                    let (success, time) =
                        process_event(event.clone(), signer.clone(), event_channel.clone()).await?;
                    add_offset(&offset_store, event.id, time, success).await;
                }

                Ok(())
            }
            .await;

            if let Err(e) = result {
                tracing::error!("Nostr notification handler failed: {e}");
            }
        });

        Ok(tasks)
    }

    async fn sync_once(&self) -> Result<SyncReport> {
        let client = &self.client;
        client
            .client
            .connect()
            .and_wait(client.push_timeout())
            .await;
        client.connected.store(true, Ordering::SeqCst);
        if !client
            .client
            .relays()
            .await
            .values()
            .any(|relay| relay.status() == RelayStatus::Connected)
        {
            return Err(Error::Network("no relay reachable".to_string()));
        }

        let since = catch_up_since(get_offset(&self.nostr_store).await);
        let filter = Filter::new()
            .kind(Kind::GiftWrap)
            .pubkey(client.signer.public_key())
            .since(since);
        let events = client
            .fetch_events_within(filter, Some(SortOrder::Asc), None, client.push_timeout())
            .await?;
        Ok(process_catch_up(
            events,
            &client.signer,
            &self.nostr_store,
            &self.event_channel,
        )
        .await)
    }
}

/// NIP-59 randomises a gift wrap's `created_at` up to two days into the past, so catching up
/// from the stored offset must reach back that far to see every wrap the offset has not covered.
const GIFT_WRAP_TIMESTAMP_TWEAK_SECS: u64 = 2 * 24 * 60 * 60;

fn catch_up_since(offset: Timestamp) -> Timestamp {
    Timestamp::from_secs(
        offset
            .as_secs()
            .saturating_sub(GIFT_WRAP_TIMESTAMP_TWEAK_SECS),
    )
}

async fn process_catch_up(
    events: Vec<Event>,
    signer: &Keys,
    offset_store: &Arc<dyn NostrRepository>,
    event_channel: &NostrEventChannel,
) -> SyncReport {
    let mut report = SyncReport::default();
    let signer = Arc::new(signer.clone());
    for event in events {
        if !should_process(Box::new(event.clone()), offset_store, Timestamp::zero()).await {
            continue;
        }
        let id = event.id;
        let Ok((success, time)) =
            process_event(Box::new(event), signer.clone(), event_channel.clone()).await
        else {
            continue;
        };
        add_offset(offset_store, id, time, success).await;
        report.processed += 1;
        if !success {
            report.failed += 1;
        }
    }
    report
}

async fn add_offset(
    db: &Arc<dyn NostrRepository>,
    event_id: EventId,
    time: Timestamp,
    success: bool,
) {
    db.add_event(NostrEventOffset {
        event_id: event_id.to_hex(),
        time,
        success,
    })
    .await
    .map_err(|e| tracing::error!("Could not store event offset: {e}"))
    .ok();
}

async fn get_offset(db: &Arc<dyn NostrRepository>) -> Timestamp {
    db.current_offset().await.unwrap_or_else(|e| {
        tracing::error!("Could not get event offset: {e}");
        Timestamp::zero()
    })
}

fn check_send_output(output: SendEventOutput, context: &str) -> Result<()> {
    for (relay, error) in &output.failed {
        tracing::warn!("{context}: relay {relay} failed: {error}");
    }
    if output.success.is_empty() {
        tracing::error!("{context}: all relays failed to accept the event");
        return Err(Error::Network(format!(
            "{context}: all relays failed to accept the event"
        )));
    }
    Ok(())
}

async fn process_event(
    event: Box<Event>,
    signer: Arc<Keys>,
    event_channel: NostrEventChannel,
) -> Result<(bool, Timestamp)> {
    let (success, time) = match event.kind {
        Kind::GiftWrap => {
            tracing::debug!(
                "Processing Nostr nip 17 direct message event with id: {}",
                event.id
            );
            match handle_nip17_direct_message(event.clone(), &signer, event_channel).await {
                Err(e) => {
                    tracing::error!("Failed to handle nip 17 direct message: {e}");
                    (false, Timestamp::zero())
                }
                Ok(_) => (true, event.created_at),
            }
        }
        _ => (true, Timestamp::zero()),
    };

    Ok((success, time))
}

async fn handle_nip17_direct_message(
    event: Box<Event>,
    signer: &Keys,
    event_channel: NostrEventChannel,
) -> Result<()> {
    if let Some(wallet_event) = decode_nip17_direct_message(&event, signer).await? {
        event_channel.publish(wallet_event);
    }
    Ok(())
}

pub(crate) async fn decode_nip17_direct_message(
    event: &Event,
    signer: &Keys,
) -> Result<Option<NostrWalletEvent>> {
    let UnwrappedGift { rumor, sender } =
        UnwrappedGift::from_gift_wrap_async(signer, event).await?;
    let sender_npub = sender.to_bech32();
    let sender_pub_key = sender.to_hex();
    if rumor.kind != nostr::event::Kind::PrivateDirectMessage {
        tracing::debug!(
            "Nostr nip 17 message with id: {} is not private direct message - ignoring",
            event.id
        );
        return Ok(None);
    }
    let event_id = event.id;
    if let Ok(data) = base58::decode(rumor.content.as_str())
        && let Ok(envelope) = borsh::from_slice::<EventEnvelope>(&data)
    {
        tracing::debug!(
            "Processing event: {} {} from {sender_npub:?} (hex: {sender_pub_key})",
            envelope.event_type,
            envelope.version
        );
        let decoded = match envelope.event_type {
            bcr_wallet_core::event::EventType::ContactPayment => {
                borsh::from_slice::<ContactPaymentPayload>(&envelope.data)
                    .ok()
                    .map(|payload| NostrWalletEvent::ContactPayment {
                        event_id,
                        payload,
                        sender,
                    })
            }
            bcr_wallet_core::event::EventType::ContactPaymentRequest => {
                borsh::from_slice::<ContactPaymentRequestPayload>(&envelope.data)
                    .ok()
                    .map(|payload| NostrWalletEvent::ContactPaymentRequest {
                        event_id,
                        payload,
                        sender,
                    })
            }
            bcr_wallet_core::event::EventType::PaymentRequestAction => {
                borsh::from_slice::<PaymentRequestActionPayload>(&envelope.data)
                    .ok()
                    .map(|payload| NostrWalletEvent::PaymentRequestAction {
                        event_id,
                        payload,
                        sender,
                    })
            }
        };
        return Ok(decoded);
    }
    if let Ok(payload) = serde_json::from_str::<cdk18::PaymentRequestPayload>(&rumor.content) {
        return Ok(Some(NostrWalletEvent::Cdk18Payment {
            event_id,
            payload,
            sender,
        }));
    }
    tracing::debug!(
        "Nostr nip 17 message with id: {} wasn't of any type we handle - ignoring",
        event.id
    );
    Ok(None)
}

async fn should_process(
    event: Box<Event>,
    offset_store: &Arc<dyn NostrRepository>,
    since: Timestamp,
) -> bool {
    valid_time(event.kind, event.created_at, since)
        && !offset_store
            .is_processed(&event.id.to_hex())
            .await
            .unwrap_or(false)
}

fn is_private_payload(payload: &str) -> bool {
    serde_json::from_str::<cdk18::PaymentRequestPayload>(payload).is_ok()
        || base58::decode(payload).is_ok_and(|d| borsh::from_slice::<EventEnvelope>(&d).is_ok())
}

fn valid_time(kind: Kind, created: Timestamp, since: Timestamp) -> bool {
    if !matches!(kind, Kind::EncryptedDirectMessage | Kind::GiftWrap) {
        created >= since
    } else {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::{DeviceMethod, DeviceRequest, Platform};
    use bcr_common::{
        cashu::{CurrencyUnit, MintUrl},
        core::NodeId,
    };
    use bcr_wallet_core::event::PaymentRequestActionKind;
    use bcr_wallet_persistence::MockNostrRepository;
    use std::str::FromStr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    async fn relay_counting_requests(status: &'static str) -> (RelayUrl, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = RelayUrl::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let _ = stream.read(&mut buf).await;
                counter.fetch_add(1, Ordering::SeqCst);
                let response = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (url, hits)
    }

    async fn transport(relays: Vec<RelayUrl>) -> Transport {
        let keys = Keypair::new(
            &bitcoin::secp256k1::Secp256k1::new(),
            &mut bitcoin::secp256k1::rand::thread_rng(),
        );
        let client = Client::new(&keys, relays).await.unwrap();
        Transport::new(Arc::new(client), Arc::new(MockNostrRepository::new()))
    }

    fn device() -> DeviceRequest {
        DeviceRequest {
            platform: Platform::Android,
            token: "token".to_string(),
        }
    }

    #[tokio::test]
    async fn push_registration_reaches_every_relay() {
        let (first, first_hits) = relay_counting_requests("204 No Content").await;
        let (second, second_hits) = relay_counting_requests("204 No Content").await;
        let transport = transport(vec![first, second]).await;
        transport
            .send_device_request(DeviceMethod::Put, device())
            .await
            .unwrap();
        assert_eq!(first_hits.load(Ordering::SeqCst), 1);
        assert_eq!(second_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn push_registration_succeeds_when_one_relay_accepts() {
        let (rejecting, _) = relay_counting_requests("404 Not Found").await;
        let (accepting, hits) = relay_counting_requests("204 No Content").await;
        let transport = transport(vec![rejecting, accepting]).await;
        transport
            .send_device_request(DeviceMethod::Put, device())
            .await
            .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let (rejecting, _) = relay_counting_requests("404 Not Found").await;
        assert!(
            self::transport(vec![rejecting])
                .await
                .send_device_request(DeviceMethod::Put, device())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn push_registration_does_not_follow_a_redirect() {
        let (target, target_hits) = relay_counting_requests("204 No Content").await;
        let location = relay_host_url(&target).unwrap();
        let status: &'static str =
            Box::leak(format!("307 Temporary Redirect\r\nlocation: {location}").into_boxed_str());
        let (redirecting, _) = relay_counting_requests(status).await;
        let result = transport(vec![redirecting])
            .await
            .send_device_request(DeviceMethod::Put, device())
            .await;
        assert!(result.is_err());
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn push_unregister_fails_when_one_relay_rejects() {
        let (accepting, _) = relay_counting_requests("204 No Content").await;
        let (rejecting, rejected_hits) = relay_counting_requests("404 Not Found").await;
        let transport = transport(vec![accepting, rejecting]).await;
        let result = transport
            .send_device_request(DeviceMethod::Delete, device())
            .await;
        assert_eq!(rejected_hits.load(Ordering::SeqCst), 1);
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_nip17_payment_request_action_is_published_with_the_seal_sender() {
        let sender = Keys::generate();
        let receiver = Keys::generate();
        let payload = PaymentRequestActionPayload::new(
            uuid::Uuid::new_v4(),
            PaymentRequestActionKind::Cancel,
            NodeId::from_str(
                "bitcrt03205b8dec12bc9e879f5b517aa32192a2550e88adcee3e54ec2c7294802568fef",
            )
            .unwrap(),
            None,
        );
        let envelope: EventEnvelope =
            bcr_wallet_core::event::Event::new_payment_request_action(payload.clone())
                .try_into()
                .unwrap();
        let gift_wrap = PrivateDirectMessageBuilder::new(
            receiver.public_key(),
            base58::encode(&borsh::to_vec(&envelope).unwrap()),
        )
        .finalize(&sender)
        .unwrap();
        let channel = NostrEventChannel::new();
        let mut received = channel.subscribe();

        handle_nip17_direct_message(Box::new(gift_wrap.clone()), &receiver, channel)
            .await
            .unwrap();

        let NostrWalletEvent::PaymentRequestAction {
            event_id,
            payload: received_payload,
            sender: received_sender,
        } = received.try_recv().unwrap()
        else {
            panic!("expected a payment request action");
        };
        assert_eq!(event_id, gift_wrap.id);
        assert_eq!(received_sender, sender.public_key());
        assert_ne!(received_sender, gift_wrap.pubkey);
        assert_eq!(
            received_payload.payment_request_id,
            payload.payment_request_id
        );
        assert_eq!(received_payload.action, payload.action);
    }

    #[test]
    fn legacy_cdk18_and_envelope_payloads_are_retried() {
        let cdk18 = serde_json::to_string(&cdk18::PaymentRequestPayload {
            id: None,
            memo: None,
            mint: MintUrl::from_str("https://mint.example").unwrap(),
            unit: CurrencyUnit::Sat,
            proofs: vec![],
        })
        .unwrap();
        let envelope: EventEnvelope = bcr_wallet_core::event::Event::new_contact_payment_request(
            ContactPaymentRequestPayload::new(
                NodeId::from_str(
                    "bitcrt03205b8dec12bc9e879f5b517aa32192a2550e88adcee3e54ec2c7294802568fef",
                )
                .unwrap(),
                0.into(),
                CurrencyUnit::Sat,
                None,
                None,
                MintUrl::from_str("https://mint.example").unwrap(),
            ),
        )
        .try_into()
        .unwrap();
        let envelope = base58::encode(&borsh::to_vec(&envelope).unwrap());

        assert!(is_private_payload(&cdk18));
        assert!(is_private_payload(&envelope));
        assert!(!is_private_payload("not a payload"));
    }

    fn memory_offset_store() -> (Arc<dyn NostrRepository>, Arc<std::sync::Mutex<Vec<String>>>) {
        let recorded = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let mut store = MockNostrRepository::new();
        let seen = recorded.clone();
        store
            .expect_is_processed()
            .returning(move |id| Ok(seen.lock().unwrap().iter().any(|r| r == id)));
        let written = recorded.clone();
        store.expect_add_event().returning(move |entry| {
            written.lock().unwrap().push(entry.event_id);
            Ok(())
        });
        (Arc::new(store), recorded)
    }

    fn payment_request_wrap(receiver: &Keys) -> Event {
        let payload = ContactPaymentRequestPayload::new(
            NodeId::from_str(
                "bitcrt03205b8dec12bc9e879f5b517aa32192a2550e88adcee3e54ec2c7294802568fef",
            )
            .unwrap(),
            bcr_common::cashu::Amount::from(21000),
            CurrencyUnit::Sat,
            None,
            None,
            MintUrl::from_str("https://mint.example.com").unwrap(),
        );
        let envelope: EventEnvelope =
            bcr_wallet_core::event::Event::new_contact_payment_request(payload)
                .try_into()
                .unwrap();
        PrivateDirectMessageBuilder::new(
            receiver.public_key(),
            base58::encode(&borsh::to_vec(&envelope).unwrap()),
        )
        .finalize(&Keys::generate())
        .unwrap()
    }

    #[tokio::test]
    async fn sync_partial_timeout_rerun_once() {
        let receiver = Keys::generate();
        let (store, recorded) = memory_offset_store();
        let channel = NostrEventChannel::new();
        let mut published = channel.subscribe();
        let wraps: Vec<Event> = (0..3).map(|_| payment_request_wrap(&receiver)).collect();

        let partial = process_catch_up(wraps[..2].to_vec(), &receiver, &store, &channel).await;
        let rerun = process_catch_up(wraps.clone(), &receiver, &store, &channel).await;

        assert_eq!(
            partial,
            SyncReport {
                processed: 2,
                failed: 0
            }
        );
        assert_eq!(
            rerun,
            SyncReport {
                processed: 1,
                failed: 0
            }
        );
        let mut ids = vec![];
        while let Ok(event) = published.try_recv() {
            ids.push(event.event_id());
        }
        let mut expected: Vec<_> = wraps.iter().map(|w| w.id).collect();
        ids.sort();
        expected.sort();
        assert_eq!(ids, expected);
        assert_eq!(recorded.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn sync_decode_failure_recorded_once() {
        let receiver = Keys::generate();
        let (store, recorded) = memory_offset_store();
        let channel = NostrEventChannel::new();
        let undecodable = payment_request_wrap(&Keys::generate());

        let first = process_catch_up(vec![undecodable.clone()], &receiver, &store, &channel).await;
        let second = process_catch_up(vec![undecodable.clone()], &receiver, &store, &channel).await;

        assert_eq!(
            first,
            SyncReport {
                processed: 1,
                failed: 1
            }
        );
        assert_eq!(second, SyncReport::default());
        assert_eq!(*recorded.lock().unwrap(), vec![undecodable.id.to_hex()]);
    }

    #[tokio::test]
    async fn sync_no_relay_reachable() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = RelayUrl::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
        drop(listener);
        let keys = Keypair::new(
            &bitcoin::secp256k1::Secp256k1::new(),
            &mut bitcoin::secp256k1::rand::thread_rng(),
        );
        let client = Arc::new(Client::new(&keys, vec![closed]).await.unwrap());
        let consumer = Consumer::new(
            client,
            Arc::new(MockNostrRepository::new()),
            NostrEventChannel::new(),
        );

        let err = consumer.sync_once().await.unwrap_err();

        assert!(matches!(err, Error::Network(m) if m == "no relay reachable"));
    }

    #[test]
    fn catch_up_reaches_back_past_the_gift_wrap_timestamp_tweak() {
        assert_eq!(catch_up_since(Timestamp::zero()), Timestamp::zero());
        assert_eq!(
            catch_up_since(Timestamp::from_secs(1_000_000)).as_secs(),
            1_000_000 - GIFT_WRAP_TIMESTAMP_TWEAK_SECS
        );
    }
}
