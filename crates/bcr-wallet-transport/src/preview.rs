use crate::{NostrWalletEvent, error::Result, nostr::decode_nip17_direct_message};
use ::nostr::{
    event::{Event, Kind},
    key::Keys,
};
use bcr_wallet_core::event::PaymentRequestActionKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushPreviewKind {
    Payment,
    PaymentRequest,
    PaymentRequestAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushPreview {
    pub kind: PushPreviewKind,
    pub amount: Option<u64>,
    pub memo: Option<String>,
    pub action: Option<String>,
}

/// Largest gift wrap content, in bytes, a preview decrypts. The payload is base58 decoded,
/// which is quadratic in its length, so the cap keeps the preview well inside a notification
/// extension's time and memory budget. A larger wrap yields no preview; the main app still
/// processes it when it syncs.
pub const MAX_GIFT_WRAP_CONTENT_BYTES: usize = 48 * 1024;

/// Decrypts a push gift wrap into a notification preview without touching any storage.
/// Returns `None` for events that are not a gift wrap, are oversized or are not a wallet event.
pub async fn decrypt_push_preview(keys: &Keys, event: &Event) -> Result<Option<PushPreview>> {
    if event.kind != Kind::GiftWrap || event.content.len() > MAX_GIFT_WRAP_CONTENT_BYTES {
        return Ok(None);
    }
    Ok(decode_nip17_direct_message(event, keys)
        .await?
        .map(PushPreview::from))
}

fn sum_proofs(proofs: &[bcr_common::cashu::Proof]) -> Option<u64> {
    proofs
        .iter()
        .try_fold(0u64, |acc, p| acc.checked_add(u64::from(p.amount)))
}

impl From<NostrWalletEvent> for PushPreview {
    fn from(event: NostrWalletEvent) -> Self {
        match event {
            NostrWalletEvent::Cdk18Payment { payload, .. } => Self {
                kind: PushPreviewKind::Payment,
                amount: sum_proofs(&payload.proofs),
                memo: payload.memo,
                action: None,
            },
            NostrWalletEvent::ContactPayment { payload, .. } => Self {
                kind: PushPreviewKind::Payment,
                amount: sum_proofs(&payload.proofs),
                memo: payload.memo,
                action: None,
            },
            NostrWalletEvent::ContactPaymentRequest { payload, .. } => Self {
                kind: PushPreviewKind::PaymentRequest,
                amount: Some(u64::from(payload.amount)),
                memo: payload.memo,
                action: None,
            },
            NostrWalletEvent::PaymentRequestAction { payload, .. } => Self {
                kind: PushPreviewKind::PaymentRequestAction,
                amount: None,
                memo: payload.reason,
                action: Some(
                    match payload.action {
                        PaymentRequestActionKind::Cancel => "cancel",
                        PaymentRequestActionKind::Reject => "reject",
                    }
                    .to_string(),
                ),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::nostr::{event::FinalizeEvent, nips::nip17::PrivateDirectMessageBuilder};
    use bcr_common::cdk_common::bitcoin::base58;
    use bcr_common::{
        cashu::{Amount, CurrencyUnit, MintUrl},
        core::NodeId,
    };
    use bcr_wallet_core::event::{
        ContactPaymentRequestPayload, Event as WalletEvent, EventEnvelope,
    };
    use std::str::FromStr;

    fn payment_request_envelope(memo: Option<String>) -> EventEnvelope {
        let payload = ContactPaymentRequestPayload::new(
            NodeId::from_str(
                "bitcrt03205b8dec12bc9e879f5b517aa32192a2550e88adcee3e54ec2c7294802568fef",
            )
            .unwrap(),
            Amount::from(21000),
            CurrencyUnit::Sat,
            memo,
            None,
            MintUrl::from_str("https://mint.example.com").unwrap(),
        );
        WalletEvent::new_contact_payment_request(payload)
            .try_into()
            .unwrap()
    }

    fn wrap(receiver: &Keys, content: String) -> Event {
        PrivateDirectMessageBuilder::new(receiver.public_key(), content)
            .finalize(&Keys::generate())
            .unwrap()
    }

    fn encode(envelope: &EventEnvelope) -> String {
        base58::encode(&borsh::to_vec(envelope).unwrap())
    }

    #[tokio::test]
    async fn preview_happy_path() {
        let receiver = Keys::generate();
        let gift_wrap = wrap(
            &receiver,
            encode(&payment_request_envelope(Some("coffee".to_string()))),
        );

        let preview = decrypt_push_preview(&receiver, &gift_wrap)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(preview.kind, PushPreviewKind::PaymentRequest);
        assert_eq!(preview.amount, Some(21000));
        assert_eq!(preview.memo.as_deref(), Some("coffee"));
    }

    #[tokio::test]
    async fn preview_not_kind_1059() {
        let keys = Keys::generate();
        let event = ::nostr::event::EventBuilder::new(Kind::TextNote, "hello")
            .finalize(&keys)
            .unwrap();
        assert!(decrypt_push_preview(&keys, &event).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn preview_unknown_event_type() {
        let receiver = Keys::generate();
        let mut raw = vec![99u8];
        raw.extend(borsh::to_vec(&"1".to_string()).unwrap());
        raw.extend(borsh::to_vec(&Vec::<u8>::new()).unwrap());
        let gift_wrap = wrap(&receiver, base58::encode(&raw));
        assert!(
            decrypt_push_preview(&receiver, &gift_wrap)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn preview_oversized_content() {
        let receiver = Keys::generate();
        let mut gift_wrap = wrap(&receiver, encode(&payment_request_envelope(None)));
        gift_wrap.content = "A".repeat(MAX_GIFT_WRAP_CONTENT_BYTES + 1);
        assert!(
            decrypt_push_preview(&receiver, &gift_wrap)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn preview_largest_allowed_within_bound() {
        let receiver = Keys::generate();
        let memo_len = 13_500;
        let gift_wrap = wrap(
            &receiver,
            encode(&payment_request_envelope(Some("m".repeat(memo_len)))),
        );
        assert!(gift_wrap.content.len() <= MAX_GIFT_WRAP_CONTENT_BYTES);

        let started = std::time::Instant::now();
        let preview = decrypt_push_preview(&receiver, &gift_wrap)
            .await
            .unwrap()
            .unwrap();

        let elapsed = started.elapsed();
        assert!(elapsed < std::time::Duration::from_secs(30));
        assert_eq!(preview.amount, Some(21000));
        assert_eq!(preview.memo.map(|m| m.len()), Some(memo_len));
    }

    #[test]
    fn sum_proofs_overflow_gives_no_amount() {
        let mk = |amt: u64| -> bcr_common::cashu::Proof {
            serde_json::from_str(&format!(
                r#"{{"amount":{amt},"id":"00ad268c4d1f5826","secret":"s","C":"02698c4e2b5f9534cd0687d87513c759790cf829aa5739184a3e3735471fbda904"}}"#
            ))
            .unwrap()
        };
        assert_eq!(sum_proofs(&[mk(u64::MAX), mk(1)]), None);
        assert_eq!(sum_proofs(&[mk(20), mk(1)]), Some(21));
    }
}
