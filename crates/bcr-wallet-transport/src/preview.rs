use crate::{NostrWalletEvent, error::Result, nostr::decode_nip17_direct_message};
use ::nostr::{event::Event, key::Keys};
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

/// Decrypts a push gift wrap into a notification preview without touching any storage.
pub async fn decrypt_push_preview(keys: &Keys, event: &Event) -> Result<Option<PushPreview>> {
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

    #[tokio::test]
    async fn preview_happy_path() {
        let sender = Keys::generate();
        let receiver = Keys::generate();
        let payload = ContactPaymentRequestPayload::new(
            NodeId::from_str(
                "bitcrt03205b8dec12bc9e879f5b517aa32192a2550e88adcee3e54ec2c7294802568fef",
            )
            .unwrap(),
            Amount::from(21000),
            CurrencyUnit::Sat,
            Some("coffee".to_string()),
            None,
            MintUrl::from_str("https://mint.example.com").unwrap(),
        );
        let envelope: EventEnvelope = WalletEvent::new_contact_payment_request(payload)
            .try_into()
            .unwrap();
        let gift_wrap = PrivateDirectMessageBuilder::new(
            receiver.public_key(),
            base58::encode(&borsh::to_vec(&envelope).unwrap()),
        )
        .finalize(&sender)
        .unwrap();

        let preview = decrypt_push_preview(&receiver, &gift_wrap)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(preview.kind, PushPreviewKind::PaymentRequest);
        assert_eq!(preview.amount, Some(21000));
        assert_eq!(preview.memo.as_deref(), Some("coffee"));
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
