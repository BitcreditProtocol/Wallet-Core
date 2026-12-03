use nostr::{event::FinalizeEvent, key::Keys, nips::nip17::PrivateDirectMessageBuilder};
use std::{fs, path::PathBuf};

const PROOFS: usize = 140;

fn main() {
    let dir = PathBuf::from(std::env::args().nth(1).expect("output directory"));
    let (sender, receiver) = (Keys::generate(), Keys::generate());
    let c = format!("02{}", "ab".repeat(32));
    let proofs: Vec<_> = (0..PROOFS)
        .map(|_| serde_json::json!({"amount": 1, "id": "0009090909090909", "secret": "s".repeat(64), "C": c}))
        .collect();
    let content =
        serde_json::json!({"mint": "https://m", "unit": "sat", "proofs": proofs}).to_string();
    let event = PrivateDirectMessageBuilder::new(receiver.public_key(), content)
        .finalize(&sender)
        .unwrap();
    fs::write(dir.join("key.bin"), receiver.secret_key().to_secret_bytes()).unwrap();
    fs::write(dir.join("event.json"), event.as_json()).unwrap();
}
