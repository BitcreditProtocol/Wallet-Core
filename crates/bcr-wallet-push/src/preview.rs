use bitcoin::Network;
use nostr::{
    event::Event,
    key::{Keys, PublicKey, SecretKey},
};
use zeroize::Zeroizing;

use crate::{PushKind, is_authentic_sender, payload, unwrap_and_classify};

/// Memory bound on the event JSON, well above a payment carrying dozens of proofs.
pub const MAX_EVENT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preview {
    pub title: &'static str,
    pub body: &'static str,
    pub specific: bool,
}

impl Preview {
    pub const GENERIC: Preview = Preview {
        title: "New activity",
        body: "Open the wallet to see what is new.",
        specific: false,
    };

    fn of(kind: PushKind) -> Preview {
        let (title, body) = match kind {
            PushKind::ContactPayment => ("Payment received", "A contact sent you a payment."),
            PushKind::Cdk18 => return Preview::GENERIC,
            PushKind::ContactPaymentRequest => {
                ("Payment request", "A contact sent you a payment request.")
            }
            PushKind::PaymentRequestAction => {
                ("Payment request update", "A payment request was updated.")
            }
        };
        Preview {
            title,
            body,
            specific: true,
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::json!({"title": self.title, "body": self.body, "specific": self.specific})
            .to_string()
    }
}

#[derive(Debug, thiserror::Error, strum::VariantArray)]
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

/// A wallet secret key that is wiped on drop and never printed.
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
    if !payload::is_complete(classified.kind, &classified.payload) {
        return Err(PreviewError::Unhandled);
    }
    if let Some(claimed) = &classified.claimed_sender
        && !is_authentic_sender(claimed, &classified.seal_sender, network)
    {
        return Err(PreviewError::UnauthenticSender);
    }
    Ok(Preview::of(classified.kind))
}

/// Text for a push notification: type-specific only for a verified event, the generic alert otherwise.
/// The key matching the gift wrap's `p` tag is used; the text never carries amounts or secrets.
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
    use std::sync::{Arc, Mutex};
    use strum::VariantArray;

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

    fn cdk18() -> String {
        payload::fixtures::cdk18_json()
    }

    #[test]
    fn genuine_events_give_specific_text() {
        let sender = Keys::generate();
        let me = Keys::generate();
        for t in 0..3 {
            let p = decrypt_push_preview(
                &[key(&me)],
                &wrap(envelope(t, &sender, 't'), &sender, &me),
                NET,
            );
            assert!(p.specific, "type {t}");
        }
    }

    #[test]
    fn cdk18_names_no_sender_so_stays_generic() {
        let sender = Keys::generate();
        let me = Keys::generate();
        let p = decrypt_push_preview(&[key(&me)], &wrap(cdk18(), &sender, &me), NET);
        assert_eq!(p, Preview::GENERIC);
    }

    #[test]
    fn payment_with_many_proofs_is_previewed() {
        let sender = Keys::generate();
        let me = Keys::generate();
        let data = payload::fixtures::payment(&node_id(&sender, 't'), 40);
        let content = base58::encode(&borsh::to_vec(&(0u8, "1.0".to_string(), data)).unwrap());
        let json = wrap(content, &sender, &me);
        assert!(json.len() > 4096);
        assert!(decrypt_push_preview(&[key(&me)], &json, NET).specific);
    }

    #[test]
    fn debug_redacts_key() {
        let keys = Keys::generate();
        let k = key(&keys);
        let shown = format!("{k:?} {:#?}", [&k]);
        let hex = keys.secret_key().to_secret_hex();
        let bytes = format!("{:?}", keys.secret_key().to_secret_bytes());
        assert!(!shown.contains(&hex));
        assert!(!shown.contains(&bytes));
        assert!(shown.contains("redacted"));
    }

    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
        type Writer = Sink;
        fn make_writer(&'a self) -> Sink {
            self.clone()
        }
    }

    #[test]
    fn key_buffer_is_wiped_when_the_key_is_dropped() {
        let me = Keys::generate();
        let mut held = std::mem::ManuallyDrop::new(key(&me));
        let at = std::ptr::addr_of!(held.secret).cast::<u8>();
        assert!((0..32).any(|i| unsafe { at.add(i).read() } != 0));
        unsafe { std::mem::ManuallyDrop::drop(&mut held) };
        assert!((0..32).all(|i| unsafe { at.add(i).read() } == 0));
    }

    #[test]
    fn logs_and_errors_hide_key() {
        let me = Keys::generate();
        let sender = Keys::generate();
        let other = Keys::generate();
        let secret = me.secret_key().to_secret_bytes();
        let hex = me.secret_key().to_secret_hex();
        let raw = format!("{secret:?}");
        let sink = Sink(Arc::default());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(sink.clone())
            .finish();
        let mut shown = String::new();
        let mut only_sender = vec![0u8];
        only_sender.extend(borsh::to_vec(&node_id(&sender, 't')).unwrap());
        let sender_only =
            base58::encode(&borsh::to_vec(&(0u8, "1.0".to_string(), only_sender)).unwrap());
        let junk_proofs = r#"{"mint":"https://m","unit":"sat","proofs":[1,2,3]}"#;
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            let genuine = wrap(envelope(0, &sender, 't'), &sender, &me);
            let forged = wrap(envelope(0, &other, 't'), &sender, &me);
            let unknown = wrap("hello".into(), &sender, &me);
            let cases = [
                (vec![key(&me)], genuine.clone(), Network::Bitcoin),
                (vec![key(&me)], forged, NET),
                (vec![key(&me)], unknown, NET),
                (vec![key(&other)], genuine.clone(), NET),
                (vec![], genuine.clone(), NET),
                (vec![key(&me)], String::new(), NET),
                (vec![key(&me)], "x".repeat(MAX_EVENT_BYTES + 1), NET),
                (
                    vec![key(&me)],
                    genuine[..genuine.len() / 2].to_string(),
                    NET,
                ),
                (vec![key(&me)], "{}".into(), NET),
                (vec![key(&me)], wrap(sender_only.clone(), &sender, &me), NET),
                (vec![key(&me)], wrap(junk_proofs.into(), &sender, &me), NET),
            ];
            for (keys, json, network) in cases {
                assert_eq!(
                    decrypt_push_preview(&keys, &json, network),
                    Preview::GENERIC
                );
                if let Err(e) = try_preview(&keys, &json, network) {
                    shown.push_str(&format!("{e} {e:?}"));
                }
            }
            for e in PreviewError::VARIANTS {
                shown.push_str(&format!("{e} {e:?}"));
            }
            for bad in [&[][..], &[0u8; 32][..], &[1u8; 5][..]] {
                if let Err(e) = PushKey::from_slice(bad) {
                    shown.push_str(&format!("{e} {e:?}"));
                }
            }
        });
        let logged = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(!logged.is_empty());
        for text in [&logged, &shown] {
            assert!(!text.contains(&hex));
            assert!(!text.contains(&raw));
        }
    }

    #[test]
    fn preview_forged_sender() {
        let me = Keys::generate();
        let attacker = Keys::generate();
        let victim = Keys::generate();
        for t in 0..3 {
            let json = wrap(envelope(t, &victim, 't'), &attacker, &me);
            assert_eq!(
                decrypt_push_preview(&[key(&me)], &json, NET),
                Preview::GENERIC
            );
        }
    }

    #[test]
    fn preview_wrong_network() {
        let me = Keys::generate();
        let sender = Keys::generate();
        let json = wrap(envelope(0, &sender, 'm'), &sender, &me);
        assert_eq!(
            decrypt_push_preview(&[key(&me)], &json, NET),
            Preview::GENERIC
        );
        let json = wrap(envelope(0, &sender, 't'), &sender, &me);
        assert_eq!(
            decrypt_push_preview(&[key(&me)], &json, Network::Bitcoin),
            Preview::GENERIC
        );
    }
}
