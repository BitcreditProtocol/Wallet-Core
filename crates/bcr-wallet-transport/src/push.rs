use crate::error::Result;
use bitcoin::{
    base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD},
    hashes::{Hash, sha256},
};
use nostr::{
    event::{EventBuilder, EventId, FinalizeEvent, Kind, Tag},
    key::{Keys, PublicKey},
    types::{RelayUrl, Timestamp, Url},
};
use serde::{Deserialize, Serialize};

pub const PUSH_PATH: &str = "push";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushPayload {
    pub event_id: EventId,
    pub recipient: PublicKey,
    pub relay_url: String,
    pub kind: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Android,
    Ios,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRequest {
    pub platform: Platform,
    pub token: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceMethod {
    Put,
    Delete,
}

impl DeviceMethod {
    pub fn as_str(&self) -> &'static str {
        match self {
            DeviceMethod::Put => "PUT",
            DeviceMethod::Delete => "DELETE",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedDeviceRequest {
    pub body: String,
    pub authorization: String,
}

pub fn push_url(host_url: &Url) -> Option<Url> {
    if host_url.cannot_be_a_base() {
        return None;
    }
    let mut url = host_url.clone();
    let path = format!("{}/{PUSH_PATH}", url.path().trim_end_matches('/'));
    url.set_path(&path);
    Some(url)
}

pub fn relay_host_url(relay: &RelayUrl) -> Option<Url> {
    let mut url = Url::parse(relay.as_str()).ok()?;
    let scheme = if url.scheme() == "wss" {
        "https"
    } else {
        "http"
    };
    url.set_scheme(scheme).ok()?;
    Some(url)
}

pub fn sign_device_request(
    keys: &Keys,
    host_url: &Url,
    method: DeviceMethod,
    request: &DeviceRequest,
    now: Timestamp,
) -> Result<SignedDeviceRequest> {
    let url = push_url(host_url).ok_or_else(|| {
        crate::error::Error::Network(format!("invalid relay host url {host_url}"))
    })?;
    let body = serde_json::to_string(request)?;
    let payload_hash = sha256::Hash::hash(body.as_bytes()).to_string();
    let event = EventBuilder::new(Kind::HttpAuth, "")
        .tag(Tag::parse(["u", url.as_str()])?)
        .tag(Tag::parse(["method", method.as_str()])?)
        .tag(Tag::parse(["payload", payload_hash.as_str()])?)
        .custom_created_at(now)
        .finalize(keys)?;
    let token = BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(&event)?);
    Ok(SignedDeviceRequest {
        body,
        authorization: format!("Nostr {token}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{event::Event, key::PublicKey};

    #[derive(Deserialize)]
    struct Fixture {
        pubkey: PublicKey,
        secret_key: String,
        host_url: Url,
        now: u64,
        requests: Vec<FixtureRequest>,
    }

    #[derive(Deserialize)]
    struct FixtureRequest {
        method: String,
        body: String,
        url: Url,
        event: Event,
    }

    fn fixture() -> Fixture {
        serde_json::from_str(include_str!("../fixtures/push_auth.json")).unwrap()
    }

    fn method_of(name: &str) -> DeviceMethod {
        match name {
            "PUT" => DeviceMethod::Put,
            "DELETE" => DeviceMethod::Delete,
            other => panic!("unexpected method {other}"),
        }
    }

    fn sign(fixture: &Fixture, host: &Url, method: &str, created_at: u64) -> SignedDeviceRequest {
        let keys = Keys::parse(&fixture.secret_key).unwrap();
        let request: DeviceRequest = serde_json::from_str(&fixture.requests[0].body).unwrap();
        sign_device_request(
            &keys,
            host,
            method_of(method),
            &request,
            Timestamp::from_secs(created_at),
        )
        .unwrap()
    }

    #[test]
    fn relay_host_url_maps_websocket_to_http_scheme() {
        let wss = RelayUrl::parse("wss://relay.example.com/prefix").unwrap();
        let ws = RelayUrl::parse("ws://127.0.0.1:7000").unwrap();
        assert_eq!(
            relay_host_url(&wss).unwrap().as_str(),
            "https://relay.example.com/prefix"
        );
        assert_eq!(relay_host_url(&ws).unwrap().scheme(), "http");
    }

    #[test]
    fn push_contract_wallet_event_matches_relay_fixture() {
        let fixture = fixture();
        for request in &fixture.requests {
            let signed = sign(&fixture, &fixture.host_url, &request.method, fixture.now);
            assert_eq!(request.url, push_url(&fixture.host_url).unwrap());
            assert_eq!(signed.body, request.body);
            let token = signed.authorization.strip_prefix("Nostr ").unwrap();
            let event: Event =
                serde_json::from_slice(&BASE64_URL_SAFE_NO_PAD.decode(token).unwrap()).unwrap();
            assert_eq!(event.id, request.event.id);
            assert_eq!(event.pubkey, fixture.pubkey);
            assert_eq!(event.tags, request.event.tags);
            assert_eq!(event.created_at, request.event.created_at);
            assert_eq!(event.content, request.event.content);
        }
    }

    #[test]
    fn push_contract_url_drops_every_trailing_slash() {
        for host in ["https://h//", "https://h///", "https://h/a//"] {
            let url = push_url(&Url::parse(host).unwrap()).unwrap();
            assert!(!url.path().contains("//"), "{url}");
        }
    }

    #[test]
    fn push_contract_url_keeps_host_path() {
        let host = Url::parse("https://relay.example.com/a").unwrap();
        let url = push_url(&host).unwrap();
        assert_eq!(url.as_str(), "https://relay.example.com/a/push");
        let slashed = Url::parse("https://relay.example.com/a/").unwrap();
        assert_eq!(push_url(&slashed).unwrap(), url);
        let root = Url::parse("https://relay.example.com").unwrap();
        assert_eq!(
            push_url(&root).unwrap().as_str(),
            "https://relay.example.com/push"
        );
    }
}
