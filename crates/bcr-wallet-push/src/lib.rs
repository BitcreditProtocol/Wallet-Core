use bitcoin::{Network, base58};
use borsh::{BorshDeserialize, BorshSerialize};
use nostr::{
    event::{Event, EventId, Kind},
    key::{Keys, PublicKey},
    nips::nip59::UnwrappedGift,
};
use serde::{Deserialize, Serialize};

pub use nostr::error::Error;

mod ffi;
mod payload;
mod preview;

pub use preview::{MAX_EVENT_BYTES, Preview, PreviewError, PushKey, decrypt_push_preview};

const NODE_ID_PREFIX: &str = "bitcr";

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum PushKind {
    ContactPayment,
    Cdk18,
    ContactPaymentRequest,
    PaymentRequestAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedSender {
    pub network: Network,
    pub npub: PublicKey,
}

#[derive(Debug, Clone)]
pub struct Classified {
    pub event_id: EventId,
    pub seal_sender: PublicKey,
    pub kind: PushKind,
    pub claimed_sender: Option<ClaimedSender>,
    pub payload: Vec<u8>,
}

/// Append only: borsh encodes each variant by its declaration order.
#[derive(
    strum::VariantArray,
    strum::Display,
    Serialize,
    Deserialize,
    Debug,
    Clone,
    PartialEq,
    BorshSerialize,
    BorshDeserialize,
)]
pub enum EventType {
    ContactPayment,
    ContactPaymentRequest,
    PaymentRequestAction,
}

#[derive(BorshSerialize, BorshDeserialize, Debug, Clone)]
pub struct EventEnvelope {
    pub event_type: EventType,
    pub version: String,
    pub data: Vec<u8>,
}

pub fn is_authentic_sender(
    claimed: &ClaimedSender,
    seal_sender: &PublicKey,
    network: Network,
) -> bool {
    claimed.network == network && claimed.npub == *seal_sender
}

pub async fn unwrap_and_classify(
    keys: &Keys,
    gift_wrap: &Event,
) -> Result<Option<Classified>, Error> {
    let UnwrappedGift { rumor, sender } =
        UnwrappedGift::from_gift_wrap_async(keys, gift_wrap).await?;
    if rumor.kind != Kind::PrivateDirectMessage {
        tracing::debug!(
            "Nostr nip 17 message with id: {} is not private direct message - ignoring",
            gift_wrap.id
        );
        return Ok(None);
    }
    let (kind, claimed_sender, payload) = classify_content(&rumor.content);
    Ok(Some(Classified {
        event_id: gift_wrap.id,
        seal_sender: sender,
        kind,
        claimed_sender,
        payload,
    }))
}

fn classify_content(content: &str) -> (PushKind, Option<ClaimedSender>, Vec<u8>) {
    if let Ok(data) = base58::decode(content)
        && let Ok(envelope) = borsh::from_slice::<EventEnvelope>(&data)
    {
        let kind = match envelope.event_type {
            EventType::ContactPayment => PushKind::ContactPayment,
            EventType::ContactPaymentRequest => PushKind::ContactPaymentRequest,
            EventType::PaymentRequestAction => PushKind::PaymentRequestAction,
        };
        let claimed = payload::claimed_sender(kind, &envelope.data);
        return (kind, claimed, envelope.data);
    }
    (PushKind::Cdk18, None, content.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_event_type_and_truncated_payload_name_no_sender() {
        let unknown = borsh::to_vec(&(42u8, "1.0".to_string(), vec![0u8; 4])).unwrap();
        assert_eq!(classify_content(&base58::encode(&unknown)).1, None);
        let truncated = borsh::to_vec(&(1u8, "1.0".to_string(), vec![0u8; 4])).unwrap();
        assert_eq!(classify_content(&base58::encode(&truncated)).1, None);
    }
}
