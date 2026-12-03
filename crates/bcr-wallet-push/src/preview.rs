use bitcoin::Network;
use nostr::{
    event::Event,
    key::{Keys, PublicKey, SecretKey},
};
use zeroize::Zeroizing;

use crate::{PushKind, is_authentic_sender, payload, unwrap_and_classify};

pub const MAX_EVENT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preview {
    pub title: &'static str,
    pub body: &'static str,
    pub specific: bool,
    pub kind: Option<PushKind>,
    pub amount: Option<u64>,
}

impl Preview {
    pub const GENERIC: Preview = Preview {
        title: "New activity",
        body: "Open the wallet to see what is new.",
        specific: false,
        kind: None,
        amount: None,
    };

    fn of(kind: PushKind, amount: Option<u64>) -> Preview {
        let (title, body) = match kind {
            PushKind::ContactPayment => ("Incoming payment", "Open the wallet to receive it."),
            PushKind::Cdk18 => return Preview::GENERIC,
            PushKind::ContactPaymentRequest => {
                ("Payment request", "Someone sent you a payment request.")
            }
            PushKind::PaymentRequestAction => {
                ("Payment request update", "A payment request was updated.")
            }
        };
        Preview {
            title,
            body,
            specific: true,
            kind: Some(kind),
            amount,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::json!({
            "title": self.title,
            "body": self.body,
            "specific": self.specific,
            "kind": self.kind.map(<&str>::from),
            "amount": self.amount,
        })
        .to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    #[error("no key")]
    NoKey,
    #[error("invalid key")]
    InvalidKey,
    #[error("no event")]
    NoEvent,
    #[error("event too large")]
    EventTooLarge,
    #[error("malformed event")]
    MalformedEvent,
    #[error("event signature invalid")]
    InvalidSignature,
    #[error("no key matches the event recipient")]
    NoMatchingKey,
    #[error("event could not be unwrapped")]
    Unwrap,
    #[error("event is not a handled payload")]
    Unhandled,
    #[error("sender not authentic")]
    UnauthenticSender,
}

pub struct PushKey {
    secret: Zeroizing<[u8; 32]>,
    public: PublicKey,
}

impl PushKey {
    pub fn from_slice(bytes: &[u8]) -> Result<Self, PreviewError> {
        if bytes.is_empty() {
            return Err(PreviewError::NoKey);
        }
        let secret = SecretKey::from_slice(bytes).map_err(|_| PreviewError::InvalidKey)?;
        let public = Keys::new(secret).public_key();
        let mut copy = Zeroizing::new([0u8; 32]);
        copy.copy_from_slice(bytes);
        Ok(Self {
            secret: copy,
            public,
        })
    }

    fn keys(&self) -> Result<Keys, PreviewError> {
        SecretKey::from_slice(&self.secret[..])
            .map(Keys::new)
            .map_err(|_| PreviewError::InvalidKey)
    }
}

impl std::fmt::Debug for PushKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PushKey(<redacted>)")
    }
}

fn try_preview(
    keys: &[PushKey],
    gift_wrap_json: &str,
    network: Network,
) -> Result<Preview, PreviewError> {
    if keys.is_empty() {
        return Err(PreviewError::NoKey);
    }
    if gift_wrap_json.is_empty() {
        return Err(PreviewError::NoEvent);
    }
    if gift_wrap_json.len() > MAX_EVENT_BYTES {
        return Err(PreviewError::EventTooLarge);
    }
    let event = Event::from_json(gift_wrap_json).map_err(|_| PreviewError::MalformedEvent)?;
    event.verify().map_err(|_| PreviewError::InvalidSignature)?;
    let key = event
        .tags
        .public_keys()
        .find_map(|p| keys.iter().find(|k| k.public == p))
        .ok_or(PreviewError::NoMatchingKey)?;
    let wallet_keys = key.keys()?;
    let classified = futures::executor::block_on(unwrap_and_classify(&wallet_keys, &event))
        .map_err(|_| PreviewError::Unwrap)?
        .ok_or(PreviewError::Unhandled)?;
    let claimed = classified
        .claimed_sender
        .as_ref()
        .ok_or(PreviewError::Unhandled)?;
    if !is_authentic_sender(claimed, &classified.seal_sender, network) {
        return Err(PreviewError::UnauthenticSender);
    }
    let amount = payload::complete_amount(classified.kind, &classified.payload)
        .ok_or(PreviewError::Unhandled)?;
    Ok(Preview::of(classified.kind, amount))
}

pub fn decrypt_push_preview(keys: &[PushKey], gift_wrap_json: &str, network: Network) -> Preview {
    try_preview(keys, gift_wrap_json, network).unwrap_or_else(|e| {
        tracing::debug!("push preview falls back to the generic alert: {e}");
        Preview::GENERIC
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload;
    use bitcoin::base58;
    use nostr::event::FinalizeEvent;
    use nostr::nips::nip17::PrivateDirectMessageBuilder;

    const NET: Network = Network::Testnet;

    fn node_id(sender: &Keys, network_char: char) -> String {
        format!("bitcr{network_char}02{}", sender.public_key().to_hex())
    }

    fn envelope(event_type: u8, claimed: &Keys, network_char: char) -> String {
        let id = node_id(claimed, network_char);
        let data = match event_type {
            0 => payload::fixtures::payment(&id, 1),
            1 => payload::fixtures::request(&id),
            _ => payload::fixtures::action(&id),
        };
        base58::encode(&borsh::to_vec(&(event_type, "1.0".to_string(), data)).unwrap())
    }

    fn wrap(content: String, sender: &Keys, receiver: &Keys) -> String {
        PrivateDirectMessageBuilder::new(receiver.public_key(), content)
            .finalize(sender)
            .unwrap()
            .as_json()
    }

    fn key(keys: &Keys) -> PushKey {
        PushKey::from_slice(&keys.secret_key().to_secret_bytes()).unwrap()
    }

    #[test]
    fn genuine_events_give_specific_text() {
        let sender = Keys::generate();
        let me = Keys::generate();
        let expected = [
            (PushKind::ContactPayment, Some(5)),
            (PushKind::ContactPaymentRequest, Some(10)),
            (PushKind::PaymentRequestAction, None),
        ];
        for (t, (kind, amount)) in expected.into_iter().enumerate() {
            let p = decrypt_push_preview(
                &[key(&me)],
                &wrap(envelope(t as u8, &sender, 't'), &sender, &me),
                NET,
            );
            assert!(p.specific, "type {t}");
            assert_eq!((p.kind, p.amount), (Some(kind), amount));
        }
    }

    #[test]
    fn unauthentic_sender_or_network_is_generic() {
        let me = Keys::generate();
        let sender = Keys::generate();
        let victim = Keys::generate();
        let mut cases: Vec<_> = (0..3)
            .map(|t| (wrap(envelope(t, &victim, 't'), &sender, &me), NET))
            .collect();
        cases.push((wrap(envelope(0, &sender, 'm'), &sender, &me), NET));
        cases.push((
            wrap(envelope(0, &sender, 't'), &sender, &me),
            Network::Bitcoin,
        ));
        cases.push((wrap(payload::fixtures::cdk18_json(), &sender, &me), NET));
        for (json, network) in cases {
            assert_eq!(
                decrypt_push_preview(&[key(&me)], &json, network),
                Preview::GENERIC
            );
        }
    }
}
