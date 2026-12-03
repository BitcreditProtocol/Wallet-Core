use bitcoin::Network;
use nostr::key::PublicKey;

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

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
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

fn proof(r: &mut Reader) -> Option<u64> {
    let amount = r.u64()?;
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
    Some(amount)
}

type Amount = Option<u64>;

fn contact_payment(r: &mut Reader, full: bool) -> Option<(ClaimedSender, Amount)> {
    r.option(|r| r.take(UUID_LEN))?;
    let sender = node_id(r)?;
    if !full {
        return Some((sender, None));
    }
    let mut total = Some(0u64);
    r.vec(|r| {
        let amount = proof(r)?;
        total = total.and_then(|sum| sum.checked_add(amount));
        Some(())
    })?;
    r.option(Reader::string)?;
    mint_url(r)?;
    r.string()?;
    r.take(8)?;
    Some((sender, total))
}

fn contact_payment_request(r: &mut Reader, full: bool) -> Option<(ClaimedSender, Amount)> {
    r.take(UUID_LEN)?;
    let sender = node_id(r)?;
    if !full {
        return Some((sender, None));
    }
    r.option(Reader::string)?;
    mint_url(r)?;
    let amount = r.u64()?;
    r.string()?;
    r.option(|r| r.take(8))?;
    r.take(8)?;
    Some((sender, Some(amount)))
}

fn payment_request_action(r: &mut Reader, full: bool) -> Option<(ClaimedSender, Amount)> {
    r.take(UUID_LEN)?;
    matches!(r.u8()?, 0 | 1).then_some(())?;
    let actor = node_id(r)?;
    if !full {
        return Some((actor, None));
    }
    r.take(8)?;
    r.option(Reader::string)?;
    Some((actor, None))
}

fn read(kind: PushKind, data: &[u8], full: bool) -> Option<(ClaimedSender, Amount)> {
    let mut r = Reader(data);
    let read = match kind {
        PushKind::ContactPayment => contact_payment(&mut r, full),
        PushKind::ContactPaymentRequest => contact_payment_request(&mut r, full),
        PushKind::PaymentRequestAction => payment_request_action(&mut r, full),
        PushKind::Cdk18 => return None,
    }?;
    if full {
        r.finished()?;
    }
    Some(read)
}

pub(crate) fn claimed_sender(kind: PushKind, data: &[u8]) -> Option<ClaimedSender> {
    read(kind, data, false).map(|(sender, _)| sender)
}

pub(crate) fn complete_amount(kind: PushKind, data: &[u8]) -> Option<Amount> {
    read(kind, data, true).map(|(_, amount)| amount)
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
        read(kind, data, true).map(|(sender, _)| sender)
    }

    #[test]
    fn sender_prefix_is_read_without_validating_the_rest() {
        let id = node_id_text('t', KEY);
        let data = payment(&id, 2);
        let prefix = &data[..1 + 4 + id.len()];
        assert!(claimed_sender(PushKind::ContactPayment, prefix).is_some());
        assert_eq!(complete_amount(PushKind::ContactPayment, prefix), None);
        assert_eq!(
            complete_amount(PushKind::ContactPayment, &data),
            Some(Some(10))
        );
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
}
