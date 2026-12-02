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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    /// `None` for cdk18, whose payload names no sender.
    pub claimed_sender: Option<ClaimedSender>,
    /// Borsh `data` of the envelope, or the raw JSON for cdk18.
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

/// Unwraps a NIP-59 gift wrap and classifies its rumor; `None` when it is not a payload the wallet handles.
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
    let classified =
        classify_content(&rumor.content).map(|(kind, claimed_sender, payload)| Classified {
            event_id: gift_wrap.id,
            seal_sender: sender,
            kind,
            claimed_sender,
            payload,
        });
    if classified.is_none() {
        tracing::debug!(
            "Nostr nip 17 message with id: {} wasn't of any type we handle - ignoring",
            gift_wrap.id
        );
    }
    Ok(classified)
}

fn classify_content(content: &str) -> Option<(PushKind, Option<ClaimedSender>, Vec<u8>)> {
    if let Ok(data) = base58::decode(content)
        && let Ok(envelope) = borsh::from_slice::<EventEnvelope>(&data)
    {
        let kind = match envelope.event_type {
            EventType::ContactPayment => PushKind::ContactPayment,
            EventType::ContactPaymentRequest => PushKind::ContactPaymentRequest,
            EventType::PaymentRequestAction => PushKind::PaymentRequestAction,
        };
        let claimed = payload::claimed_sender(kind, &envelope.data)?;
        return Some((kind, Some(claimed), envelope.data));
    }
    payload::is_cdk18(content).then(|| (PushKind::Cdk18, None, content.as_bytes().to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::event::FinalizeEvent;
    use nostr::nips::nip17::PrivateDirectMessageBuilder;

    #[test]
    fn sender_must_match_network_and_seal_sender() {
        let keys = Keys::generate();
        let other = Keys::generate();
        let claimed = ClaimedSender {
            network: Network::Testnet,
            npub: keys.public_key(),
        };
        assert!(is_authentic_sender(
            &claimed,
            &keys.public_key(),
            Network::Testnet
        ));
        assert!(!is_authentic_sender(
            &claimed,
            &keys.public_key(),
            Network::Bitcoin
        ));
        assert!(!is_authentic_sender(
            &claimed,
            &other.public_key(),
            Network::Testnet
        ));
    }

    #[test]
    fn unknown_event_type_and_truncated_payload_are_ignored() {
        let unknown = borsh::to_vec(&(42u8, "1.0".to_string(), vec![0u8; 4])).unwrap();
        assert!(classify_content(&base58::encode(&unknown)).is_none());
        let truncated = borsh::to_vec(&(1u8, "1.0".to_string(), vec![0u8; 4])).unwrap();
        assert!(classify_content(&base58::encode(&truncated)).is_none());
    }

    const GOLDEN_ACTION_ENVELOPE: &str = "0203000000312e306600000000000000000000000000000000000001014800000062697463726d30323739626536363765663964636262616335356130363239356365383730623037303239626663646232646365323864393539663238313562313666383137393800f153650000000000";
    const GENERATOR_X_ONLY: &str =
        "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

    fn golden_bytes() -> Vec<u8> {
        (0..GOLDEN_ACTION_ENVELOPE.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&GOLDEN_ACTION_ENVELOPE[i..i + 2], 16).unwrap())
            .collect()
    }

    fn wrap_content(content: String, sender: &Keys, receiver: &Keys) -> Event {
        PrivateDirectMessageBuilder::new(receiver.public_key(), content)
            .finalize(sender)
            .unwrap()
    }

    #[test]
    fn envelope_keeps_its_wire_bytes() {
        let bytes = golden_bytes();
        assert_eq!(bytes.len(), 114);
        let envelope: EventEnvelope = borsh::from_slice(&bytes).unwrap();
        assert_eq!(envelope.event_type, EventType::PaymentRequestAction);
        assert_eq!(envelope.version, "1.0");
        assert_eq!(envelope.data.len(), 102);
        assert_eq!(borsh::to_vec(&envelope).unwrap(), bytes);
    }

    #[test]
    fn golden_action_envelope_is_classified() {
        let sender = Keys::generate();
        let receiver = Keys::generate();
        let wrap = wrap_content(base58::encode(&golden_bytes()), &sender, &receiver);
        let classified = futures::executor::block_on(unwrap_and_classify(&receiver, &wrap))
            .unwrap()
            .expect("classified");
        assert_eq!(classified.kind, PushKind::PaymentRequestAction);
        assert_eq!(classified.seal_sender, sender.public_key());
        let claimed = classified.claimed_sender.expect("claimed sender");
        assert_eq!(claimed.network, Network::Bitcoin);
        assert_eq!(claimed.npub.to_hex(), GENERATOR_X_ONLY);
        assert_eq!(classified.payload, golden_bytes()[12..]);
        assert!(is_authentic_sender(
            &claimed,
            &claimed.npub,
            Network::Bitcoin
        ));
        assert!(!is_authentic_sender(
            &claimed,
            &claimed.npub,
            Network::Testnet
        ));
    }
}
