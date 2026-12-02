//! Shape checks for the payloads the wallet decodes, so a preview is specific only for an event the wallet will also decode.
use bitcoin::Network;
use nostr::key::PublicKey;
use serde::Deserialize;

use crate::{ClaimedSender, NODE_ID_PREFIX, PushKind};

const UUID_LEN: usize = 16;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn len(&mut self) -> Option<usize> {
        let len = u32::from_le_bytes(self.take(4)?.try_into().ok()?);
        usize::try_from(len).ok()
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.len()?;
        self.take(len)
    }

    fn string(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.bytes()?).ok()
    }

    fn option<T>(&mut self, item: impl FnOnce(&mut Self) -> Option<T>) -> Option<Option<T>> {
        match self.u8()? {
            0 => Some(None),
            1 => item(self).map(Some),
            _ => None,
        }
    }

    fn vec(&mut self, mut item: impl FnMut(&mut Self) -> Option<()>) -> Option<()> {
        let count = self.len()?;
        if count > self.0.len() {
            return None;
        }
        (0..count).try_for_each(|_| item(self))
    }

    fn finished(&self) -> Option<()> {
        self.0.is_empty().then_some(())
    }
}

fn node_id(r: &mut Reader) -> Option<ClaimedSender> {
    let rest = r.string()?.strip_prefix(NODE_ID_PREFIX)?;
    let mut chars = rest.chars();
    let network = match chars.next()? {
        'm' => Network::Bitcoin,
        't' => Network::Testnet,
        'T' => Network::Testnet4,
        's' => Network::Signet,
        'r' => Network::Regtest,
        _ => return None,
    };
    let key: bitcoin::secp256k1::PublicKey = chars.as_str().parse().ok()?;
    let (xonly, _) = key.x_only_public_key();
    Some(ClaimedSender {
        network,
        npub: PublicKey::from_byte_array(xonly.serialize()),
    })
}

fn mint_url(r: &mut Reader) -> Option<()> {
    is_mint_url(r.string()?).then_some(())
}

fn is_mint_url(url: &str) -> bool {
    url.trim_end_matches('/')
        .split_once("://")
        .is_some_and(|(_, rest)| !rest.is_empty())
}

fn is_secret_key_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_keyset_id(bytes: &[u8]) -> bool {
    matches!((bytes.len(), bytes.first()), (8, Some(0)) | (33, Some(1)))
}

fn string_list(r: &mut Reader) -> Option<()> {
    r.vec(|r| r.string().map(drop))
}

fn proof(r: &mut Reader) -> Option<()> {
    r.take(8)?;
    is_keyset_id(r.bytes()?).then_some(())?;
    r.string()?;
    bitcoin::secp256k1::PublicKey::from_slice(r.take(33)?).ok()?;
    r.option(|r| {
        [r.string()?, r.string()?, r.string()?]
            .into_iter()
            .all(is_secret_key_hex)
            .then_some(())
    })?;
    r.option(|r| match r.u8()? {
        0 => {
            r.string()?;
            r.option(string_list).map(drop)
        }
        1 => string_list(r),
        _ => None,
    })?;
    Some(())
}

fn contact_payment(r: &mut Reader, full: bool) -> Option<ClaimedSender> {
    r.option(|r| r.take(UUID_LEN))?;
    let sender = node_id(r)?;
    if !full {
        return Some(sender);
    }
    r.vec(proof)?;
    r.option(Reader::string)?;
    mint_url(r)?;
    r.string()?;
    r.take(8)?;
    Some(sender)
}

fn contact_payment_request(r: &mut Reader, full: bool) -> Option<ClaimedSender> {
    r.take(UUID_LEN)?;
    let sender = node_id(r)?;
    if !full {
        return Some(sender);
    }
    r.option(Reader::string)?;
    mint_url(r)?;
    r.take(8)?;
    r.string()?;
    r.option(|r| r.take(8))?;
    r.take(8)?;
    Some(sender)
}

fn payment_request_action(r: &mut Reader, full: bool) -> Option<ClaimedSender> {
    r.take(UUID_LEN)?;
    matches!(r.u8()?, 0 | 1).then_some(())?;
    let actor = node_id(r)?;
    if !full {
        return Some(actor);
    }
    r.take(8)?;
    r.option(Reader::string)?;
    Some(actor)
}

fn read(kind: PushKind, data: &[u8], full: bool) -> Option<ClaimedSender> {
    let mut r = Reader(data);
    let sender = match kind {
        PushKind::ContactPayment => contact_payment(&mut r, full),
        PushKind::ContactPaymentRequest => contact_payment_request(&mut r, full),
        PushKind::PaymentRequestAction => payment_request_action(&mut r, full),
        PushKind::Cdk18 => return None,
    }?;
    if full {
        r.finished()?;
    }
    Some(sender)
}

/// The sender an envelope's borsh `data` starts with. The wallet's own decode validates the rest.
pub(crate) fn claimed_sender(kind: PushKind, data: &[u8]) -> Option<ClaimedSender> {
    read(kind, data, false)
}

/// Whether the whole `data` has the layout the wallet decodes, so a preview is never shown for a payload the wallet rejects.
pub(crate) fn is_complete(kind: PushKind, data: &[u8]) -> bool {
    kind == PushKind::Cdk18 || read(kind, data, true).is_some()
}

#[derive(Deserialize)]
struct Cdk18Proof {
    #[serde(rename = "amount")]
    _amount: u64,
    id: String,
    #[serde(rename = "secret")]
    _secret: String,
    #[serde(rename = "C")]
    c: String,
}

#[derive(Deserialize)]
struct Cdk18Payload {
    mint: String,
    #[serde(rename = "unit")]
    _unit: String,
    proofs: Vec<Cdk18Proof>,
}

fn is_keyset_id_hex(id: &str) -> bool {
    let version = match id.len() {
        16 => "00",
        66 => "01",
        _ => return false,
    };
    id.starts_with(version) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `content` has the layout of a cdk18 payment payload.
pub(crate) fn is_cdk18(content: &str) -> bool {
    let Ok(payload) = serde_json::from_str::<Cdk18Payload>(content) else {
        return false;
    };
    is_mint_url(&payload.mint)
        && payload.proofs.iter().all(|p| {
            is_keyset_id_hex(&p.id) && p.c.parse::<bitcoin::secp256k1::PublicKey>().is_ok()
        })
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    pub const KEY: &str = "03205b8dec12bc9e879f5b517aa32192a2550e88adcee3e54ec2c7294802568fef";

    pub fn node_id_text(network_char: char, key_hex: &str) -> String {
        format!("{NODE_ID_PREFIX}{network_char}{key_hex}")
    }

    pub fn proof_bytes() -> Vec<u8> {
        let c: [u8; 33] = hex(KEY).try_into().unwrap();
        let mut kid = vec![0u8];
        kid.extend([9u8; 7]);
        borsh::to_vec(&(
            5u64,
            kid,
            "secret".to_string(),
            c,
            None::<String>,
            None::<String>,
        ))
        .unwrap()
    }

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    pub fn payment(node_id: &str, proofs: usize) -> Vec<u8> {
        let mut data = vec![0u8];
        data.extend(borsh::to_vec(node_id).unwrap());
        data.extend((proofs as u32).to_le_bytes());
        (0..proofs).for_each(|_| data.extend(proof_bytes()));
        data.extend(borsh::to_vec(&(None::<String>, "https://mint.example", "sat", 1u64)).unwrap());
        data
    }

    pub fn request(node_id: &str) -> Vec<u8> {
        let mut data = vec![7u8; UUID_LEN];
        data.extend(borsh::to_vec(node_id).unwrap());
        data.extend(
            borsh::to_vec(&(
                None::<String>,
                "https://mint.example",
                10u64,
                "sat",
                None::<u64>,
                1u64,
            ))
            .unwrap(),
        );
        data
    }

    pub fn action(node_id: &str) -> Vec<u8> {
        let mut data = vec![7u8; UUID_LEN];
        data.push(1);
        data.extend(borsh::to_vec(node_id).unwrap());
        data.extend(borsh::to_vec(&(1u64, None::<String>)).unwrap());
        data
    }

    pub fn cdk18_json() -> String {
        let id = "0009090909090909";
        format!(
            r#"{{"mint":"https://m","unit":"sat","proofs":[{{"amount":1,"id":"{id}","secret":"s","C":"{KEY}"}}]}}"#
        )
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    fn sender(kind: PushKind, data: &[u8]) -> Option<ClaimedSender> {
        read(kind, data, true)
    }

    #[test]
    fn sender_prefix_is_read_without_validating_the_rest() {
        let id = node_id_text('t', KEY);
        let data = payment(&id, 2);
        let prefix = &data[..1 + 4 + id.len()];
        assert!(claimed_sender(PushKind::ContactPayment, prefix).is_some());
        assert!(!is_complete(PushKind::ContactPayment, prefix));
        assert!(is_complete(PushKind::ContactPayment, &data));
    }

    #[test]
    fn full_payloads_give_their_claimed_sender() {
        let id = node_id_text('t', KEY);
        for (kind, data) in [
            (PushKind::ContactPayment, payment(&id, 3)),
            (PushKind::ContactPaymentRequest, request(&id)),
            (PushKind::PaymentRequestAction, action(&id)),
        ] {
            let claimed = sender(kind, &data).expect("sender");
            assert_eq!(claimed.network, Network::Testnet);
        }
    }

    #[test]
    fn payload_with_only_a_sender_is_rejected() {
        let id = node_id_text('t', KEY);
        let mut data = vec![0u8];
        data.extend(borsh::to_vec(&id).unwrap());
        assert!(sender(PushKind::ContactPayment, &data).is_none());
        let mut data = vec![7u8; UUID_LEN];
        data.extend(borsh::to_vec(&id).unwrap());
        assert!(sender(PushKind::ContactPaymentRequest, &data).is_none());
    }

    #[test]
    fn truncated_or_padded_payloads_are_rejected() {
        let id = node_id_text('t', KEY);
        for (kind, data) in [
            (PushKind::ContactPayment, payment(&id, 2)),
            (PushKind::ContactPaymentRequest, request(&id)),
            (PushKind::PaymentRequestAction, action(&id)),
        ] {
            assert!(sender(kind, &data[..data.len() - 1]).is_none());
            let mut padded = data.clone();
            padded.push(0);
            assert!(sender(kind, &padded).is_none());
        }
    }

    #[test]
    fn malformed_node_ids_and_proofs_are_rejected() {
        for id in [
            node_id_text('x', KEY),
            node_id_text('t', "zz"),
            "nonsense".to_string(),
        ] {
            assert!(sender(PushKind::PaymentRequestAction, &action(&id)).is_none());
        }
        let mut data = payment(&node_id_text('t', KEY), 1);
        let at = data.windows(6).position(|w| w == b"secret").unwrap();
        data[at - 4 - 33 - 1..at - 4 - 1].fill(0xff);
        assert!(sender(PushKind::ContactPayment, &data).is_none());
        assert!(sender(PushKind::ContactPayment, &[0, 255, 255, 255, 255, 1]).is_none());
    }

    #[test]
    fn every_network_char_is_read() {
        for (c, network) in [
            ('m', Network::Bitcoin),
            ('t', Network::Testnet),
            ('T', Network::Testnet4),
            ('s', Network::Signet),
            ('r', Network::Regtest),
        ] {
            let data = action(&node_id_text(c, KEY));
            assert_eq!(
                sender(PushKind::PaymentRequestAction, &data)
                    .unwrap()
                    .network,
                network
            );
        }
    }

    #[test]
    fn cdk18_needs_decodable_proofs() {
        assert!(is_cdk18(&cdk18_json()));
        assert!(is_cdk18(r#"{"mint":"https://m","unit":"sat","proofs":[]}"#));
        assert!(!is_cdk18(
            r#"{"mint":"https://m","unit":"sat","proofs":[1,2,3]}"#
        ));
        assert!(!is_cdk18(&cdk18_json().replace("https://m", "m")));
        assert!(!is_cdk18(&cdk18_json().replace("0009090909090909", "zz")));
    }
}
