use bcr_wallet_push::{EventEnvelope, EventType};
use bitcoin::base58;
use nostr::{event::FinalizeEvent, key::Keys, nips::nip17::PrivateDirectMessageBuilder};
use std::{fs, path::PathBuf};

const PROOFS: u32 = 160;

fn main() {
    let dir = PathBuf::from(std::env::args().nth(1).expect("output directory"));
    let (sender, receiver) = (Keys::generate(), Keys::generate());
    let mut c = [2u8; 33];
    c[1..].copy_from_slice(&sender.public_key().to_bytes());
    let proof = (
        1u64,
        vec![0u8; 8],
        "s".repeat(64),
        c,
        None::<String>,
        None::<String>,
    );
    let payment = (
        None::<[u8; 16]>,
        format!("bitcrt02{}", sender.public_key().to_hex()),
        vec![proof; PROOFS as usize],
        None::<String>,
        "https://m",
        "sat",
        1u64,
    );
    let envelope = EventEnvelope {
        event_type: EventType::ContactPayment,
        version: "1.0".to_string(),
        data: borsh::to_vec(&payment).unwrap(),
    };
    let content = base58::encode(&borsh::to_vec(&envelope).unwrap());
    let event = PrivateDirectMessageBuilder::new(receiver.public_key(), content)
        .finalize(&sender)
        .unwrap();
    fs::write(dir.join("key.bin"), receiver.secret_key().to_secret_bytes()).unwrap();
    fs::write(dir.join("event.json"), event.as_json()).unwrap();
}
