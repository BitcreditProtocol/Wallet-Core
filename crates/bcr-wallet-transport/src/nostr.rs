use crate::{
    ClientApi, ConsumerApi, NostrEventChannel, NostrWalletEvent, SortOrder, TransportApi,
    error::{Error, Result},
    push::{DeviceMethod, DeviceRequest, push_url, relay_host_url, sign_device_request},
};
use async_trait::async_trait;
use bcr_common::{cashu::nut18 as cdk18, cdk_common::bitcoin::base58};
use bcr_wallet_core::event::{
    ContactPaymentPayload, ContactPaymentRequestPayload, EventEnvelope, PaymentRequestActionPayload,
};
use bcr_wallet_persistence::{NostrEventOffset, NostrQueuedMessage, NostrRepository};
use bcr_wallet_push::{Classified, PushKind};
use bitcoin::secp256k1::Keypair;
use futures::StreamExt;
use nostr::{
    event::{Event, EventId, FinalizeEvent, Kind},
    filter::Filter,
    key::{Keys, PublicKey},
    nips::{
        nip17::PrivateDirectMessageBuilder,
        nip19::{FromBech32, Nip19Profile},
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

    async fn has_connected_relays(&self) -> bool {
        self.client
            .relays()
            .await
            .values()
            .any(|relay| relay.status() == RelayStatus::Connected)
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
        if events.is_empty() && !self.has_connected_relays().await {
            tracing::error!("Failed to fetch Nostr events: no relay is reachable");
            return Err(Error::Network("No Nostr relay is reachable".to_string()));
        }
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
        self.client.has_connected_relays().await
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

async fn decode_nip17_direct_message(
    event: &Event,
    signer: &Keys,
) -> Result<Option<NostrWalletEvent>> {
    let Some(classified) = bcr_wallet_push::unwrap_and_classify(signer, event).await? else {
        return Ok(None);
    };
    let Classified {
        event_id,
        seal_sender: sender,
        kind,
        payload,
        ..
    } = classified;
    tracing::debug!(
        "Processing event: {event_id} {kind:?} from {}",
        sender.to_hex()
    );
    let decoded = match kind {
        PushKind::ContactPayment => borsh::from_slice::<ContactPaymentPayload>(&payload)
            .ok()
            .map(|payload| NostrWalletEvent::ContactPayment {
                event_id,
                payload,
                sender,
            }),
        PushKind::ContactPaymentRequest => {
            borsh::from_slice::<ContactPaymentRequestPayload>(&payload)
                .ok()
                .map(|payload| NostrWalletEvent::ContactPaymentRequest {
                    event_id,
                    payload,
                    sender,
                })
        }
        PushKind::PaymentRequestAction => {
            borsh::from_slice::<PaymentRequestActionPayload>(&payload)
                .ok()
                .map(|payload| NostrWalletEvent::PaymentRequestAction {
                    event_id,
                    payload,
                    sender,
                })
        }
        PushKind::Cdk18 => serde_json::from_slice::<cdk18::PaymentRequestPayload>(&payload)
            .ok()
            .map(|payload| NostrWalletEvent::Cdk18Payment {
                event_id,
                payload,
                sender,
            }),
    };
    Ok(decoded)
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
    use nostr::event::FinalizeUnsignedEvent;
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
    async fn fetch_fails_when_no_relay_is_reachable() {
        let (refusing, _) = relay_counting_requests("400 Bad Request").await;
        let transport = transport(vec![refusing]).await;
        let fetched = transport.fetch_gift_wraps_since(Timestamp::zero()).await;
        assert!(matches!(fetched, Err(Error::Network(_))), "{fetched:?}");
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

    const NODE_ID: &str =
        "bitcrt03205b8dec12bc9e879f5b517aa32192a2550e88adcee3e54ec2c7294802568fef";

    fn node_id() -> NodeId {
        NodeId::from_str(NODE_ID).unwrap()
    }

    fn mint() -> MintUrl {
        MintUrl::from_str("https://mint.example").unwrap()
    }

    fn envelope_content<T: borsh::BorshSerialize>(
        event: bcr_wallet_core::event::Event<T>,
    ) -> String {
        let envelope: EventEnvelope = event.try_into().unwrap();
        base58::encode(&borsh::to_vec(&envelope).unwrap())
    }

    fn wrap(content: String, sender: &Keys, receiver: &Keys) -> Event {
        PrivateDirectMessageBuilder::new(receiver.public_key(), content)
            .finalize(sender)
            .unwrap()
    }

    fn contact_payment_content() -> String {
        envelope_content(bcr_wallet_core::event::Event::new_contact_payment(
            ContactPaymentPayload {
                payment_request_id: Some(uuid::Uuid::new_v4()),
                sender: node_id(),
                proofs: vec![],
                memo: None,
                mint: mint(),
                unit: CurrencyUnit::Sat,
                created_at: 1,
            },
        ))
    }

    fn cdk18_content() -> String {
        serde_json::to_string(&cdk18::PaymentRequestPayload {
            id: None,
            memo: None,
            mint: mint(),
            unit: CurrencyUnit::Sat,
            proofs: vec![],
        })
        .unwrap()
    }

    fn payment_request_content() -> String {
        envelope_content(bcr_wallet_core::event::Event::new_contact_payment_request(
            ContactPaymentRequestPayload::new(
                node_id(),
                5.into(),
                CurrencyUnit::Sat,
                None,
                None,
                mint(),
            ),
        ))
    }

    fn payment_request_action_content() -> String {
        envelope_content(bcr_wallet_core::event::Event::new_payment_request_action(
            PaymentRequestActionPayload::new(
                uuid::Uuid::new_v4(),
                PaymentRequestActionKind::Reject,
                node_id(),
                None,
            ),
        ))
    }

    /// The wallet's own decoding of a rumor, independent of `unwrap_and_classify`.
    fn wallet_oracle(content: &str) -> Option<(PushKind, Option<NodeId>)> {
        if let Ok(data) = base58::decode(content)
            && let Ok(envelope) = borsh::from_slice::<EventEnvelope>(&data)
        {
            return match envelope.event_type {
                bcr_wallet_core::event::EventType::ContactPayment => {
                    borsh::from_slice::<ContactPaymentPayload>(&envelope.data)
                        .ok()
                        .map(|p| (PushKind::ContactPayment, Some(p.sender)))
                }
                bcr_wallet_core::event::EventType::ContactPaymentRequest => {
                    borsh::from_slice::<ContactPaymentRequestPayload>(&envelope.data)
                        .ok()
                        .map(|p| (PushKind::ContactPaymentRequest, Some(p.sender)))
                }
                bcr_wallet_core::event::EventType::PaymentRequestAction => {
                    borsh::from_slice::<PaymentRequestActionPayload>(&envelope.data)
                        .ok()
                        .map(|p| (PushKind::PaymentRequestAction, Some(p.actor)))
                }
            };
        }
        serde_json::from_str::<cdk18::PaymentRequestPayload>(content)
            .ok()
            .map(|_| (PushKind::Cdk18, None))
    }

    fn as_claimed(id: &NodeId) -> bcr_wallet_push::ClaimedSender {
        bcr_wallet_push::ClaimedSender {
            network: id.network(),
            npub: id.npub(),
        }
    }

    async fn assert_wallet_and_push_agree(content: String, expected: PushKind) {
        let sender = Keys::generate();
        let receiver = Keys::generate();
        let gift_wrap = wrap(content.clone(), &sender, &receiver);

        let classified = bcr_wallet_push::unwrap_and_classify(&receiver, &gift_wrap)
            .await
            .unwrap()
            .expect("classified");
        let decoded = decode_nip17_direct_message(&gift_wrap, &receiver)
            .await
            .unwrap()
            .expect("decoded");
        let (oracle_kind, oracle_sender) = wallet_oracle(&content).expect("oracle decodes");

        assert_eq!(classified.kind, expected);
        assert_eq!(classified.seal_sender, sender.public_key());
        assert_eq!(classified.event_id, decoded.event_id());
        let kind = match &decoded {
            NostrWalletEvent::ContactPayment { .. } => PushKind::ContactPayment,
            NostrWalletEvent::Cdk18Payment { .. } => PushKind::Cdk18,
            NostrWalletEvent::ContactPaymentRequest { .. } => PushKind::ContactPaymentRequest,
            NostrWalletEvent::PaymentRequestAction { .. } => PushKind::PaymentRequestAction,
        };
        assert_eq!(classified.kind, kind);
        assert_eq!(classified.kind, oracle_kind);
        assert_eq!(
            classified.claimed_sender,
            oracle_sender.as_ref().map(as_claimed)
        );
    }

    const GOLDEN_ACTION_ENVELOPE: &str = "0203000000312e306600000000000000000000000000000000000001014800000062697463726d30323739626536363765663964636262616335356130363239356365383730623037303239626663646232646365323864393539663238313562313666383137393800f153650000000000";
    const GENERATOR_ACTOR: &str =
        "bitcrm0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

    fn golden_action_content() -> String {
        let bytes: Vec<u8> = (0..GOLDEN_ACTION_ENVELOPE.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&GOLDEN_ACTION_ENVELOPE[i..i + 2], 16).unwrap())
            .collect();
        base58::encode(&bytes)
    }

    #[test]
    fn wallet_types_serialize_to_the_golden_envelope() {
        let envelope: EventEnvelope = bcr_wallet_core::event::Event::new_payment_request_action(
            PaymentRequestActionPayload {
                payment_request_id: uuid::Uuid::from_u128(1),
                action: PaymentRequestActionKind::Reject,
                actor: NodeId::from_str(GENERATOR_ACTOR).unwrap(),
                acted_at: 1_700_000_000,
                reason: None,
            },
        )
        .try_into()
        .unwrap();
        assert_eq!(
            base58::encode(&borsh::to_vec(&envelope).unwrap()),
            golden_action_content()
        );
    }

    #[tokio::test]
    async fn golden_action_envelope_agrees_with_wallet_decoding() {
        let content = golden_action_content();
        assert_wallet_and_push_agree(content.clone(), PushKind::PaymentRequestAction).await;
        let (_, actor) = wallet_oracle(&content).unwrap();
        let actor = actor.unwrap();
        assert_eq!(actor.network(), bitcoin::Network::Bitcoin);
        let sender = Keys::generate();
        let receiver = Keys::generate();
        let classified =
            bcr_wallet_push::unwrap_and_classify(&receiver, &wrap(content, &sender, &receiver))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(classified.claimed_sender, Some(as_claimed(&actor)));
    }

    #[tokio::test]
    async fn every_network_char_agrees_with_node_id() {
        for c in ['m', 't', 'T', 's', 'r'] {
            let text = format!("bitcr{c}{}", &GENERATOR_ACTOR[6..]);
            let actor = NodeId::from_str(&text).unwrap();
            let content =
                envelope_content(bcr_wallet_core::event::Event::new_payment_request_action(
                    PaymentRequestActionPayload::new(
                        uuid::Uuid::from_u128(1),
                        PaymentRequestActionKind::Reject,
                        actor.clone(),
                        None,
                    ),
                ));
            let receiver = Keys::generate();
            let classified = bcr_wallet_push::unwrap_and_classify(
                &receiver,
                &wrap(content, &Keys::generate(), &receiver),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(classified.claimed_sender, Some(as_claimed(&actor)));
        }
    }

    #[tokio::test]
    async fn unknown_event_type_is_ignored_by_wallet_and_push() {
        let mut data = base58::decode(&golden_action_content()).unwrap();
        data[0] = 3;
        let content = base58::encode(&data);
        assert!(wallet_oracle(&content).is_none());
        let receiver = Keys::generate();
        let gift_wrap = wrap(content, &Keys::generate(), &receiver);
        assert!(
            bcr_wallet_push::unwrap_and_classify(&receiver, &gift_wrap)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn agree_contact_payment() {
        assert_wallet_and_push_agree(contact_payment_content(), PushKind::ContactPayment).await;
    }

    #[tokio::test]
    async fn payment_with_every_proof_shape_agrees_and_is_previewed() {
        use bcr_common::cashu::{
            Amount, HTLCWitness, Id, P2PKWitness, Proof, ProofDleq, SecretKey, Witness,
            secret::Secret,
        };
        let proof = |witness: Option<Witness>, dleq: bool| {
            let mut p = Proof::new(
                Amount::from(8),
                Id::from_str("00deadbeef123456").unwrap(),
                Secret::generate(),
                SecretKey::generate().public_key(),
            );
            p.witness = witness;
            if dleq {
                p.dleq = Some(ProofDleq::new(
                    SecretKey::generate(),
                    SecretKey::generate(),
                    SecretKey::generate(),
                ));
            }
            p
        };
        let proofs = vec![
            proof(None, false),
            proof(None, true),
            proof(
                Some(Witness::P2PKWitness(P2PKWitness {
                    signatures: vec!["ab".into()],
                })),
                true,
            ),
            proof(
                Some(Witness::HTLCWitness(HTLCWitness {
                    preimage: "ab".into(),
                    signatures: Some(vec!["cd".into()]),
                })),
                true,
            ),
            proof(
                Some(Witness::HTLCWitness(HTLCWitness {
                    preimage: "ab".into(),
                    signatures: None,
                })),
                false,
            ),
        ];
        let sender = Keys::generate();
        let receiver = Keys::generate();
        let claimed =
            NodeId::from_str(&format!("bitcrt02{}", sender.public_key().to_hex())).unwrap();
        let content = envelope_content(bcr_wallet_core::event::Event::new_contact_payment(
            ContactPaymentPayload {
                payment_request_id: None,
                sender: claimed,
                proofs,
                memo: Some("m".into()),
                mint: mint(),
                unit: CurrencyUnit::Sat,
                created_at: 1,
            },
        ));
        let gift_wrap = wrap(content.clone(), &sender, &receiver);
        assert!(wallet_oracle(&content).is_some());
        assert!(
            decode_nip17_direct_message(&gift_wrap, &receiver)
                .await
                .unwrap()
                .is_some()
        );
        let key =
            bcr_wallet_push::PushKey::from_slice(&receiver.secret_key().to_secret_bytes()).unwrap();
        let preview = bcr_wallet_push::decrypt_push_preview(
            &[key],
            &gift_wrap.as_json(),
            bitcoin::Network::Testnet,
        );
        assert!(preview.specific);
    }

    #[tokio::test]
    async fn agree_cdk18() {
        assert_wallet_and_push_agree(cdk18_content(), PushKind::Cdk18).await;
    }

    #[tokio::test]
    async fn agree_payment_request() {
        assert_wallet_and_push_agree(payment_request_content(), PushKind::ContactPaymentRequest)
            .await;
    }

    #[tokio::test]
    async fn agree_payment_request_action() {
        assert_wallet_and_push_agree(
            payment_request_action_content(),
            PushKind::PaymentRequestAction,
        )
        .await;
    }

    #[tokio::test]
    async fn agree_non_dm() {
        let sender = Keys::generate();
        let receiver = Keys::generate();
        let rumor = nostr::event::EventBuilder::new(Kind::TextNote, "hello")
            .finalize_unsigned(sender.public_key());
        let gift_wrap = nostr::nips::nip59::GiftWrapBuilder::new(receiver.public_key(), rumor)
            .finalize(&sender)
            .unwrap();
        assert!(
            bcr_wallet_push::unwrap_and_classify(&receiver, &gift_wrap)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            decode_nip17_direct_message(&gift_wrap, &receiver)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn agree_garbage_content() {
        let sender = Keys::generate();
        let receiver = Keys::generate();
        let gift_wrap = wrap("not a payload".into(), &sender, &receiver);
        assert!(
            bcr_wallet_push::unwrap_and_classify(&receiver, &gift_wrap)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            decode_nip17_direct_message(&gift_wrap, &receiver)
                .await
                .unwrap()
                .is_none()
        );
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
}
