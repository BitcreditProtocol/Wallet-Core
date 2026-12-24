use crate::{Error, Result};
use async_trait::async_trait;
use bcr_common::{
    cashu::{self, Proof},
    client::{
        mint::{Client as MintClient, Error as MintError, Result as MintResult},
        treasury::web_ep as TreasuryEp,
    },
    core, ecash,
    wire::{
        attestation as wire_attestation,
        clowder::{self as wire_clowder, ConnectedMintsResponse},
        common::ProtestOutcome,
        keys::{self as wire_keys, KeysetInfoFilters},
        melt as wire_melt, mint as wire_mint, swap as wire_swap,
    },
};
use bcr_wallet_core::{
    SendSync,
    types::{ClowderBeta, MeltEstimation, MeltFeeRateEstimate},
};
use bitcoin::secp256k1;
use std::{collections::HashMap, future::Future, sync::Mutex, time::Duration};
use tracing::debug;

const PROTEST_TIMEOUT: Duration = Duration::from_secs(60);

async fn bounded_protest<T>(
    timeout: Duration,
    call: impl Future<Output = MintResult<ProtestOutcome<T>>>,
) -> Result<ProtestOutcome<T>> {
    tokio::time::timeout(timeout, call)
        .await
        .map_err(|_| Error::MintClientServiceUnavailable("protest timed out".to_string()))?
        .map_err(Error::from)
}

/// Connect and total-request limits applied to every call to a mint.
#[derive(Debug, Clone, Copy)]
pub struct MintTimeouts {
    pub connect: Duration,
    pub request: Duration,
}

impl Default for MintTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(5),
            request: Duration::from_secs(30),
        }
    }
}

async fn timed<T, E: From<MintError>>(
    limit: Duration,
    fut: impl Future<Output = std::result::Result<T, E>>,
) -> std::result::Result<T, E> {
    tokio::time::timeout(limit, fut).await.unwrap_or_else(|_| {
        Err(MintError::Internal(format!("mint request timed out after {limit:?}")).into())
    })
}

pub struct SwapCommitmentResult {
    pub inputs_ys: Vec<cashu::PublicKey>,
    pub outputs: Vec<cashu::BlindedMessage>,
    pub expiry: u64,
    pub commitment: secp256k1::schnorr::Signature,
    pub ephemeral_secret: secp256k1::SecretKey,
    pub body_content: String,
    pub wallet_key: cashu::PublicKey,
}

pub struct MeltQuoteResult {
    pub quote_id: uuid::Uuid,
    pub expiry: u64,
    pub amount: bitcoin::Amount,
    pub commitment: secp256k1::schnorr::Signature,
    pub ephemeral_secret: secp256k1::SecretKey,
    pub body_content: String,
}

async fn post_swap_commitment_inner(
    client: &MintClient,
    inputs: Vec<cashu::Proof>,
    outputs: Vec<cashu::BlindedMessage>,
    expiry_seconds: time::Duration,
    alpha_pk: secp256k1::PublicKey,
    attestation: wire_attestation::IssuanceAttestation,
) -> Result<SwapCommitmentResult> {
    let ephemeral_keypair = core::generate_random_keypair();
    let ephemeral_secret = secp256k1::SecretKey::from_keypair(&ephemeral_keypair);
    let wallet_pk = secp256k1::PublicKey::from_keypair(&ephemeral_keypair);
    let wallet_key = cashu::PublicKey::from(wallet_pk);

    let fingerprints: Vec<_> = inputs
        .into_iter()
        .map(wire_keys::ProofFingerprint::try_from)
        .collect::<std::result::Result<_, cashu::nut00::Error>>()?;
    let inputs_ys = fingerprints
        .iter()
        .map(|fp| fp.y.into())
        .collect::<Vec<_>>();
    let sent_digest = wire_attestation::fp_digest(&fingerprints);
    let expiry = (time::OffsetDateTime::now_utc() + expiry_seconds).unix_timestamp() as u64;
    debug!("HTTP call to commit_swap on {}", client.mint_url());
    let (committed_content, commitment) = client
        .commit_swap(
            fingerprints,
            outputs
                .iter()
                .cloned()
                .map(ecash::BlindedMessage::try_from)
                .collect::<ecash::Result<_>>()?,
            expiry,
            wallet_pk,
            alpha_pk,
            attestation.clone(),
        )
        .await?;
    let committed_body: wire_swap::SwapCommitmentRequest =
        bcr_common::core::signature::deserialize_borsh_msg(&committed_content)?;
    if committed_body.inputs.attestation != attestation
        || wire_attestation::fp_digest(&committed_body.inputs.inputs) != sent_digest
    {
        return Err(Error::SwapCommitmentMismatch);
    }
    Ok(SwapCommitmentResult {
        inputs_ys,
        outputs,
        expiry,
        commitment,
        ephemeral_secret,
        body_content: committed_content,
        wallet_key,
    })
}

const MELT_QUOTE_EXPIRY_MARGIN_SECS: u64 = 60;

fn validate_melt_quote_response(
    response_body: &wire_melt::MeltQuoteOnchainResponseBody,
    amount: bitcoin::Amount,
    network_fee: bitcoin::Amount,
    melt_fee: bitcoin::Amount,
    credit_fee: bitcoin::Amount,
    now: u64,
) -> Result<()> {
    let matches = response_body.amount == amount
        && response_body.network_fee == network_fee
        && response_body.melt_fee == melt_fee
        && response_body.credit_fee == credit_fee
        && response_body.expiry > now + MELT_QUOTE_EXPIRY_MARGIN_SECS;
    if !matches {
        return Err(Error::MeltQuoteMismatch);
    }
    Ok(())
}

async fn post_melt_quote_onchain_inner(
    client: &MintClient,
    inputs: Vec<cashu::Proof>,
    amount: bitcoin::Amount,
    network_fee: bitcoin::Amount,
    melt_fee: bitcoin::Amount,
    credit_fee: bitcoin::Amount,
    address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
    alpha_pk: secp256k1::PublicKey,
    attestation: wire_attestation::IssuanceAttestation,
) -> Result<MeltQuoteResult> {
    let ephemeral_keypair = core::generate_random_keypair();
    let ephemeral_secret = secp256k1::SecretKey::from_keypair(&ephemeral_keypair);
    let wallet_key = cashu::PublicKey::from(secp256k1::PublicKey::from_keypair(&ephemeral_keypair));

    let fingerprints: Vec<_> = inputs
        .into_iter()
        .map(wire_keys::ProofFingerprint::try_from)
        .collect::<std::result::Result<_, cashu::nut00::Error>>()?;
    let sent_digest = wire_attestation::fp_digest(&fingerprints);
    let (content, commitment) = client
        .onchain_melt_quote(
            fingerprints,
            address.clone(),
            amount,
            network_fee,
            *wallet_key,
            alpha_pk,
            attestation.clone(),
        )
        .await?;
    let response_body: wire_melt::MeltQuoteOnchainResponseBody =
        bcr_common::core::signature::deserialize_borsh_msg(&content)?;
    let echoed = wire_attestation::fp_digest(&response_body.inputs.inputs) == sent_digest
        && response_body.inputs.attestation == attestation
        && response_body.address == address
        && response_body.wallet_key == *wallet_key;
    if !echoed {
        return Err(Error::MeltQuoteMismatch);
    }
    let now = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
    validate_melt_quote_response(
        &response_body,
        amount,
        network_fee,
        melt_fee,
        credit_fee,
        now,
    )?;
    Ok(MeltQuoteResult {
        quote_id: response_body.quote,
        expiry: response_body.expiry,
        amount: response_body.amount,
        commitment,
        ephemeral_secret,
        body_content: content,
    })
}

/// Builds the connector for a mint URL
pub type ClientFactory = dyn Fn(url::Url) -> std::sync::Arc<dyn ClowderMintConnector> + Send + Sync;

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ClowderMintConnector: SendSync + std::fmt::Debug {
    fn mint_url(&self) -> &url::Url;
    async fn post_restore(
        &self,
        request: cashu::RestoreRequest,
    ) -> MintResult<Vec<(cashu::BlindedMessage, cashu::BlindSignature)>>;
    async fn post_check_state(
        &self,
        request: cashu::CheckStateRequest,
    ) -> MintResult<Vec<cashu::ProofState>>;
    async fn get_mint_keyset(&self, keyset_id: ecash::Id) -> MintResult<ecash::KeySet>;
    async fn get_mint_keysets(&self) -> MintResult<Vec<ecash::KeySetInfo>>;
    async fn get_clowder_betas(&self) -> MintResult<Vec<ClowderBeta>>;
    async fn post_online_exchange(
        &self,
        alpha_proofs: Vec<Proof>,
        exchange_path: Vec<secp256k1::PublicKey>,
    ) -> MintResult<Vec<Proof>>;
    async fn get_clowder_id(&self) -> MintResult<secp256k1::PublicKey>;
    async fn post_clowder_path(
        &self,
        origin_mint_url: url::Url,
    ) -> MintResult<ConnectedMintsResponse>;
    async fn get_alpha_keysets(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<Vec<cashu::KeySet>>;
    async fn get_alpha_offline(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<wire_clowder::OfflineResponse>;
    async fn get_alpha_status(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<wire_clowder::AlphaStateResponse>;
    async fn get_alpha_substitute(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<wire_clowder::ConnectedMintResponse>;
    async fn post_offline_exchange(
        &self,
        proofs: Vec<wire_keys::ProofFingerprint>,
        locks: Vec<bitcoin::hashes::sha256::Hash>,
        wallet_pubkey: secp256k1::PublicKey,
        wallet_signature: secp256k1::schnorr::Signature,
        mint_pk: secp256k1::PublicKey,
    ) -> MintResult<Vec<Proof>>;
    async fn post_swap_commitment(
        &self,
        inputs: Vec<cashu::Proof>,
        outputs: Vec<cashu::BlindedMessage>,
        expiry_seconds: time::Duration,
        alpha_pk: secp256k1::PublicKey,
        attestation: wire_attestation::IssuanceAttestation,
    ) -> Result<SwapCommitmentResult>;
    async fn post_swap_committed(
        &self,
        inputs: Vec<cashu::Proof>,
        outputs: Vec<cashu::BlindedMessage>,
        commitment: secp256k1::schnorr::Signature,
    ) -> Result<Vec<cashu::BlindSignature>>;
    async fn post_protest_swap(
        &self,
        req: &wire_swap::SwapProtestRequest,
    ) -> Result<ProtestOutcome<Vec<ecash::BlindSignature>>>;
    async fn post_melt_estimate_onchain(&self, amount: bitcoin::Amount) -> Result<MeltEstimation>;
    async fn get_credit_exchange_fee_ppk(&self) -> Result<u64>;
    async fn post_melt_quote_onchain(
        &self,
        inputs: Vec<cashu::Proof>,
        amount: bitcoin::Amount,
        network_fee: bitcoin::Amount,
        melt_fee: bitcoin::Amount,
        credit_fee: bitcoin::Amount,
        address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
        alpha_pk: secp256k1::PublicKey,
        attestation: wire_attestation::IssuanceAttestation,
    ) -> Result<MeltQuoteResult>;
    async fn post_melt_onchain(
        &self,
        req: wire_melt::MeltOnchainRequest,
    ) -> Result<wire_melt::MeltOnchainResponse>;
    async fn post_protest_melt(
        &self,
        req: &wire_melt::MeltProtestRequest,
    ) -> Result<ProtestOutcome<bitcoin::Txid>>;
    async fn post_mint_quote_onchain(
        &self,
        req: wire_mint::OnchainMintQuoteRequest,
    ) -> Result<wire_mint::OnchainMintQuoteResponse>;
    async fn post_mint_onchain(
        &self,
        req: wire_mint::OnchainMintRequest,
    ) -> Result<wire_mint::OnchainMintResponse>;
    async fn post_mint_onchain_reclaim(
        &self,
        req: wire_mint::OnchainMintReclaimRequest,
    ) -> Result<wire_mint::OnchainMintResponse>;
    async fn get_mint_onchain_quote_status(
        &self,
        qid: uuid::Uuid,
    ) -> Result<wire_mint::OnchainMintQuoteStatusResponse>;
    async fn get_mint_onchain_config(&self) -> Result<wire_mint::OnchainMintConfigResponse>;
    async fn post_protest_mint(
        &self,
        req: &wire_mint::MintProtestRequest,
    ) -> Result<ProtestOutcome<Vec<cashu::BlindSignature>>>;
    async fn post_attest_issuance(
        &self,
        request: wire_attestation::IssuanceAttestationRequest,
    ) -> Result<wire_attestation::IssuanceAttestation>;
}

#[derive(Debug, Default)]
struct KeysetCache(Mutex<HashMap<ecash::Id, ecash::KeySet>>);

impl KeysetCache {
    async fn get_or_fetch(
        &self,
        id: ecash::Id,
        fetch: impl Future<Output = MintResult<ecash::KeySet>>,
    ) -> MintResult<ecash::KeySet> {
        if let Some(keyset) = self.0.lock().expect("keyset cache").get(&id) {
            return Ok(keyset.clone());
        }
        let keyset = fetch.await?;
        if keyset.id == id && cashu::KeySet::from(keyset.clone()).verify_id().is_ok() {
            self.0
                .lock()
                .expect("keyset cache")
                .insert(id, keyset.clone());
        }
        Ok(keyset)
    }
}

async fn get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: std::result::Result<url::Url, url::ParseError>,
) -> Result<T> {
    let url = url.expect("mint url error");
    debug!("HTTP call to {url}");
    let res = client.get(url).send().await?;
    Ok(res.error_for_status()?.json().await?)
}

#[derive(Debug, Clone)]
pub struct HttpClientExt {
    main: MintClient,
    secondary: reqwest::Client,
    request_timeout: Duration,
    keysets: std::sync::Arc<KeysetCache>,
}

impl HttpClientExt {
    pub fn new(cdk_url: url::Url, timeouts: MintTimeouts) -> Self {
        let secondary = bcr_common::client::reqwest_client_builder()
            .connect_timeout(timeouts.connect)
            .timeout(timeouts.request)
            .build()
            .expect("mint http client");
        Self {
            main: MintClient::new(cdk_url),
            secondary,
            request_timeout: timeouts.request,
            keysets: Default::default(),
        }
    }
}

#[async_trait]
impl ClowderMintConnector for HttpClientExt {
    fn mint_url(&self) -> &url::Url {
        self.main.mint_url()
    }

    async fn post_restore(
        &self,
        request: cashu::RestoreRequest,
    ) -> MintResult<Vec<(cashu::BlindedMessage, cashu::BlindSignature)>> {
        debug!("HTTP call to post_restore");
        timed(self.request_timeout, self.main.restore(request.outputs)).await
    }

    async fn post_check_state(
        &self,
        request: cashu::CheckStateRequest,
    ) -> MintResult<Vec<cashu::ProofState>> {
        debug!("HTTP call to post_check_state");
        timed(self.request_timeout, self.main.check_state(request.ys)).await
    }

    async fn get_mint_keyset(&self, keyset_id: ecash::Id) -> MintResult<ecash::KeySet> {
        self.keysets
            .get_or_fetch(keyset_id, async {
                debug!("HTTP call to get_mint_keyset");
                #[allow(deprecated)]
                timed(self.request_timeout, self.main.keys_v1(keyset_id.into())).await
            })
            .await
    }

    async fn get_mint_keysets(&self) -> MintResult<Vec<ecash::KeySetInfo>> {
        debug!("HTTP call to get_mint_keysets");
        timed(
            self.request_timeout,
            self.main.list_keyset_info(KeysetInfoFilters::default()),
        )
        .await
    }

    /// Active alpha keysets
    async fn get_alpha_keysets(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<Vec<cashu::KeySet>> {
        debug!("Clowder client call to get_alpha_keysets for {alpha_id}");
        let response = timed(
            self.request_timeout,
            self.main.get_active_keysets(&alpha_id),
        )
        .await?;
        Ok(response.keysets)
    }

    /// Is Alpha Offline
    async fn get_alpha_offline(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<wire_clowder::OfflineResponse> {
        debug!("Clowder client call to get_alpha_offline for {alpha_id}");
        timed(self.request_timeout, self.main.get_offline(&alpha_id)).await
    }

    /// Determines the status of a mint from the view of the requested Beta
    async fn get_alpha_status(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<wire_clowder::AlphaStateResponse> {
        debug!(
            "Clowder client call to get_alpha_status on {} for {alpha_id}",
            self.mint_url().to_string()
        );
        timed(self.request_timeout, self.main.get_status(&alpha_id)).await
    }

    /// Determines the substitute beta of an alpha mint
    async fn get_alpha_substitute(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<wire_clowder::ConnectedMintResponse> {
        debug!(
            "Clowder client call to get_alpha_substitute on {} for {alpha_id}",
            self.mint_url().to_string()
        );
        timed(self.request_timeout, self.main.get_substitute(&alpha_id)).await
    }

    async fn get_clowder_betas(&self) -> MintResult<Vec<ClowderBeta>> {
        debug!("Clowder client call to get_clowder_betas");
        let response = timed(self.request_timeout, self.main.get_betas()).await?;
        Ok(response
            .mints
            .into_iter()
            .map(|m| ClowderBeta {
                url: m.mint,
                clowder_id: m.node_id,
            })
            .collect())
    }

    async fn post_offline_exchange(
        &self,
        proofs: Vec<wire_keys::ProofFingerprint>,
        locks: Vec<bitcoin::hashes::sha256::Hash>,
        wallet_pubkey: secp256k1::PublicKey,
        wallet_signature: secp256k1::schnorr::Signature,
        mint_pk: secp256k1::PublicKey,
    ) -> MintResult<Vec<Proof>> {
        debug!("Clowder client call to post_offline_exchange");
        let response = timed(
            self.request_timeout,
            self.main
                .exchange_offline(proofs, locks, wallet_pubkey, wallet_signature, mint_pk),
        )
        .await?;
        Ok(response.0)
    }

    async fn post_online_exchange(
        &self,
        alpha_proofs: Vec<Proof>,
        exchange_path: Vec<secp256k1::PublicKey>,
    ) -> MintResult<Vec<Proof>> {
        debug!("Clowder client call to post_online_exchange");
        let proofs = timed(
            self.request_timeout,
            self.main.exchange_online(alpha_proofs, exchange_path),
        )
        .await?;
        Ok(proofs)
    }

    async fn get_clowder_id(&self) -> MintResult<secp256k1::PublicKey> {
        debug!("Clowder client call to get_clowder_id");
        let response = timed(self.request_timeout, self.main.get_info()).await?;
        Ok(response.node_id)
    }

    async fn post_clowder_path(
        &self,
        origin_mint_url: url::Url,
    ) -> MintResult<ConnectedMintsResponse> {
        debug!("Clowder client call to post_clowder_path for mint url {origin_mint_url}");
        timed(self.request_timeout, self.main.post_path(origin_mint_url)).await
    }

    async fn post_swap_commitment(
        &self,
        inputs: Vec<cashu::Proof>,
        outputs: Vec<cashu::BlindedMessage>,
        expiry_seconds: time::Duration,
        alpha_pk: secp256k1::PublicKey,
        attestation: wire_attestation::IssuanceAttestation,
    ) -> Result<SwapCommitmentResult> {
        timed(
            self.request_timeout,
            post_swap_commitment_inner(
                &self.main,
                inputs,
                outputs,
                expiry_seconds,
                alpha_pk,
                attestation,
            ),
        )
        .await
    }

    async fn post_swap_committed(
        &self,
        inputs: Vec<cashu::Proof>,
        outputs: Vec<cashu::BlindedMessage>,
        commitment: secp256k1::schnorr::Signature,
    ) -> Result<Vec<cashu::BlindSignature>> {
        debug!("HTTP call to post_swap_committed on {}", self.mint_url());
        let signatures = timed(
            self.request_timeout,
            self.main.swap(
                inputs
                    .into_iter()
                    .map(ecash::Proof::try_from)
                    .collect::<ecash::Result<_>>()?,
                outputs
                    .into_iter()
                    .map(ecash::BlindedMessage::try_from)
                    .collect::<ecash::Result<_>>()?,
                commitment,
            ),
        )
        .await?;
        Ok(signatures.into_iter().map(Into::into).collect())
    }

    async fn post_protest_swap(
        &self,
        req: &wire_swap::SwapProtestRequest,
    ) -> Result<ProtestOutcome<Vec<ecash::BlindSignature>>> {
        debug!("HTTP call to protest_swap on {}", self.mint_url());
        bounded_protest(PROTEST_TIMEOUT, self.main.protest_swap(req)).await
    }

    async fn post_melt_estimate_onchain(&self, amount: bitcoin::Amount) -> Result<MeltEstimation> {
        debug!(
            "HTTP call to post_melt_estimate_onchain on {}",
            self.mint_url()
        );
        let estimate = timed(
            self.request_timeout,
            self.main.onchain_melt_estimate(amount, None),
        )
        .await?;
        Ok(MeltEstimation {
            tx_vsize: estimate.tx_vsize,
            fee_rates: estimate
                .feerates
                .into_iter()
                .map(|fr| MeltFeeRateEstimate {
                    target_blocks: fr.target_blocks,
                    sat_per_vb: fr.sat_per_vb,
                })
                .collect(),
            melt_fee: estimate.melt_fee.to_sat(),
            melt_fee_ppk: estimate.melt_fee_ppk,
        })
    }

    async fn get_credit_exchange_fee_ppk(&self) -> Result<u64> {
        let config = timed(self.request_timeout, self.main.onchain_melt_config()).await?;
        Ok(config.credit_exchange_fee_ppk)
    }

    async fn post_melt_quote_onchain(
        &self,
        inputs: Vec<cashu::Proof>,
        amount: bitcoin::Amount,
        network_fee: bitcoin::Amount,
        melt_fee: bitcoin::Amount,
        credit_fee: bitcoin::Amount,
        address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
        alpha_pk: secp256k1::PublicKey,
        attestation: wire_attestation::IssuanceAttestation,
    ) -> Result<MeltQuoteResult> {
        timed(
            self.request_timeout,
            post_melt_quote_onchain_inner(
                &self.main,
                inputs,
                amount,
                network_fee,
                melt_fee,
                credit_fee,
                address,
                alpha_pk,
                attestation,
            ),
        )
        .await
    }

    async fn post_melt_onchain(
        &self,
        req: wire_melt::MeltOnchainRequest,
    ) -> Result<wire_melt::MeltOnchainResponse> {
        let url = self
            .mint_url()
            .join(TreasuryEp::MELT_ONCHAIN_V1_EXT)
            .expect("melt_onchain url error");
        debug!("HTTP call to melt_onchain on {url}");

        let res = self.secondary.post(url).json(&req).send().await?;
        match res.error_for_status_ref() {
            Ok(_) => {
                let response: wire_melt::MeltOnchainResponse = res.json().await?;
                Ok(response)
            }
            Err(err) => {
                let status = err.status();
                let body = res.text().await.unwrap_or_default();

                tracing::error!(
                    "post_melt_onchain failed: status={:?}, body={}",
                    status,
                    body
                );

                Err(err.into())
            }
        }
    }

    async fn post_protest_melt(
        &self,
        req: &wire_melt::MeltProtestRequest,
    ) -> Result<ProtestOutcome<bitcoin::Txid>> {
        debug!("HTTP call to protest_melt on {}", self.mint_url());
        bounded_protest(PROTEST_TIMEOUT, self.main.protest_melt(req)).await
    }

    async fn post_mint_quote_onchain(
        &self,
        req: wire_mint::OnchainMintQuoteRequest,
    ) -> Result<wire_mint::OnchainMintQuoteResponse> {
        let url = self
            .mint_url()
            .join(TreasuryEp::MINTQUOTE_ONCHAIN_V1_EXT)
            .expect("mint_quote_onchain url error");
        debug!("HTTP call to mint_quote_onchain on {url}");

        let res = self.secondary.post(url).json(&req).send().await?;
        match res.error_for_status_ref() {
            Ok(_) => {
                let response: wire_mint::OnchainMintQuoteResponse = res.json().await?;
                Ok(response)
            }
            Err(err) => {
                let status = err.status();
                let body = res.text().await.unwrap_or_default();

                tracing::error!(
                    "post_mint_quote_onchain failed: status={:?}, body={}",
                    status,
                    body
                );

                Err(err.into())
            }
        }
    }

    async fn post_mint_onchain(
        &self,
        req: wire_mint::OnchainMintRequest,
    ) -> Result<wire_mint::OnchainMintResponse> {
        let url = self
            .mint_url()
            .join(TreasuryEp::MINT_ONCHAIN_V1_EXT)
            .expect("mint_onchain url error");
        debug!("HTTP call to mint_onchain on {url}");

        let res = self.secondary.post(url).json(&req).send().await?;

        match res.error_for_status_ref() {
            Ok(_) => {
                let response: wire_mint::OnchainMintResponse = res.json().await?;
                Ok(response)
            }
            Err(err) => {
                let status = err.status();
                let body = res.text().await.unwrap_or_default();

                tracing::error!(
                    "post_mint_onchain failed: status={:?}, body={}",
                    status,
                    body
                );

                Err(err.into())
            }
        }
    }

    async fn post_mint_onchain_reclaim(
        &self,
        req: wire_mint::OnchainMintReclaimRequest,
    ) -> Result<wire_mint::OnchainMintResponse> {
        let url = self
            .mint_url()
            .join(TreasuryEp::MINT_ONCHAIN_RECLAIM_V1_EXT)
            .expect("mint_onchain_reclaim url error");
        debug!("HTTP call to mint_onchain_reclaim on {url}");

        let res = self.secondary.post(url).json(&req).send().await?;
        Ok(res.error_for_status()?.json().await?)
    }

    async fn get_mint_onchain_quote_status(
        &self,
        qid: uuid::Uuid,
    ) -> Result<wire_mint::OnchainMintQuoteStatusResponse> {
        let path = TreasuryEp::MINTQUOTE_ONCHAIN_STATUS_V1_EXT.replace("{qid}", &qid.to_string());
        get_json(&self.secondary, self.mint_url().join(&path)).await
    }

    async fn get_mint_onchain_config(&self) -> Result<wire_mint::OnchainMintConfigResponse> {
        let url = self.mint_url().join(TreasuryEp::MINT_ONCHAIN_CONFIG_V1_EXT);
        get_json(&self.secondary, url).await
    }

    async fn post_protest_mint(
        &self,
        req: &wire_mint::MintProtestRequest,
    ) -> Result<ProtestOutcome<Vec<cashu::BlindSignature>>> {
        debug!("HTTP call to protest_mint on {}", self.mint_url());
        bounded_protest(PROTEST_TIMEOUT, self.main.protest_mint(req)).await
    }

    async fn post_attest_issuance(
        &self,
        request: wire_attestation::IssuanceAttestationRequest,
    ) -> Result<wire_attestation::IssuanceAttestation> {
        debug!(
            "HTTP call to post_attest_issuance on {}",
            self.main.mint_url()
        );
        Ok(timed(
            self.request_timeout,
            self.main.post_attest_issuance(&request),
        )
        .await?)
    }
}

/// A client wrapper that forwards wallet events to sentinel nodes.
///
/// This client wraps the standard HTTP client and sends monitoring events
/// to randomly selected sentinel nodes after performing mint, swap, and melt operations.
#[derive(Debug, Clone)]
pub struct SentinelClient {
    main: MintClient,
    secondary: reqwest::Client,
    request_timeout: Duration,
    keysets: std::sync::Arc<KeysetCache>,
}

impl SentinelClient {
    pub fn new(client: HttpClientExt) -> Self {
        let HttpClientExt {
            main,
            secondary,
            request_timeout,
            keysets,
        } = client;
        Self {
            main,
            secondary,
            request_timeout,
            keysets,
        }
    }
}

#[async_trait]
impl ClowderMintConnector for SentinelClient {
    fn mint_url(&self) -> &url::Url {
        self.main.mint_url()
    }

    async fn post_restore(
        &self,
        request: cashu::RestoreRequest,
    ) -> MintResult<Vec<(cashu::BlindedMessage, cashu::BlindSignature)>> {
        debug!("HTTP call to post_restore on sentinel");
        timed(self.request_timeout, self.main.restore(request.outputs)).await
    }
    async fn post_check_state(
        &self,
        request: cashu::CheckStateRequest,
    ) -> MintResult<Vec<cashu::ProofState>> {
        debug!("HTTP call to post_check_state on sentinel");
        timed(self.request_timeout, self.main.check_state(request.ys)).await
    }
    async fn get_mint_keyset(&self, keyset_id: ecash::Id) -> MintResult<ecash::KeySet> {
        self.keysets
            .get_or_fetch(keyset_id, async {
                debug!("HTTP call to get_mint_keyset on sentinel");
                #[allow(deprecated)]
                timed(self.request_timeout, self.main.keys_v1(keyset_id.into())).await
            })
            .await
    }
    async fn get_mint_keysets(&self) -> MintResult<Vec<ecash::KeySetInfo>> {
        debug!("HTTP call to get_mint_keysets on sentinel");
        timed(
            self.request_timeout,
            self.main.list_keyset_info(KeysetInfoFilters::default()),
        )
        .await
    }

    /// Active alpha keysets
    async fn get_alpha_keysets(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<Vec<cashu::KeySet>> {
        debug!("Clowder client call to get_alpha_keysets on sentinel for {alpha_id}");
        let response = timed(
            self.request_timeout,
            self.main.get_active_keysets(&alpha_id),
        )
        .await?;
        Ok(response.keysets)
    }

    /// Is Alpha Offline
    async fn get_alpha_offline(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<wire_clowder::OfflineResponse> {
        debug!("Clowder client call to get_alpha_offline on sentinel for {alpha_id}");
        timed(self.request_timeout, self.main.get_offline(&alpha_id)).await
    }

    /// Determines the status of a mint from the view of the requested Beta
    async fn get_alpha_status(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<wire_clowder::AlphaStateResponse> {
        debug!("Clowder client call to get_alpha_status on sentinel");
        timed(self.request_timeout, self.main.get_status(&alpha_id)).await
    }

    /// Determines the substitute beta of an alpha mint
    async fn get_alpha_substitute(
        &self,
        alpha_id: secp256k1::PublicKey,
    ) -> MintResult<wire_clowder::ConnectedMintResponse> {
        debug!("Clowder client call to get_alpha_substitute on sentinel");
        timed(self.request_timeout, self.main.get_substitute(&alpha_id)).await
    }

    async fn get_clowder_betas(&self) -> MintResult<Vec<ClowderBeta>> {
        debug!("Clowder client call to get_clowder_betas on sentinel");
        let response = timed(self.request_timeout, self.main.get_betas()).await?;
        Ok(response
            .mints
            .into_iter()
            .map(|m| ClowderBeta {
                url: m.mint,
                clowder_id: m.node_id,
            })
            .collect())
    }

    async fn post_offline_exchange(
        &self,
        proofs: Vec<wire_keys::ProofFingerprint>,
        locks: Vec<bitcoin::hashes::sha256::Hash>,
        wallet_pubkey: secp256k1::PublicKey,
        wallet_signature: secp256k1::schnorr::Signature,
        mint_pk: secp256k1::PublicKey,
    ) -> MintResult<Vec<Proof>> {
        debug!("Clowder client call to post_offline_exchange on sentinel");
        let response = timed(
            self.request_timeout,
            self.main
                .exchange_offline(proofs, locks, wallet_pubkey, wallet_signature, mint_pk),
        )
        .await?;
        Ok(response.0)
    }

    async fn post_online_exchange(
        &self,
        alpha_proofs: Vec<Proof>,
        exchange_path: Vec<secp256k1::PublicKey>,
    ) -> MintResult<Vec<Proof>> {
        debug!("Clowder client call to post_online_exchange on sentinel");
        let proofs = timed(
            self.request_timeout,
            self.main.exchange_online(alpha_proofs, exchange_path),
        )
        .await?;
        Ok(proofs)
    }

    async fn get_clowder_id(&self) -> MintResult<secp256k1::PublicKey> {
        debug!("Clowder client call to get_clowder_id on sentinel");
        let response = timed(self.request_timeout, self.main.get_info()).await?;
        Ok(response.node_id)
    }

    async fn post_clowder_path(
        &self,
        origin_mint_url: url::Url,
    ) -> MintResult<ConnectedMintsResponse> {
        debug!(
            "Clowder client call to post_clowder_path on sentinel for mint url {origin_mint_url}"
        );
        timed(self.request_timeout, self.main.post_path(origin_mint_url)).await
    }

    async fn post_swap_commitment(
        &self,
        inputs: Vec<cashu::Proof>,
        outputs: Vec<cashu::BlindedMessage>,
        expiry_seconds: time::Duration,
        alpha_pk: secp256k1::PublicKey,
        attestation: wire_attestation::IssuanceAttestation,
    ) -> Result<SwapCommitmentResult> {
        timed(
            self.request_timeout,
            post_swap_commitment_inner(
                &self.main,
                inputs,
                outputs,
                expiry_seconds,
                alpha_pk,
                attestation,
            ),
        )
        .await
    }

    async fn post_swap_committed(
        &self,
        inputs: Vec<cashu::Proof>,
        outputs: Vec<cashu::BlindedMessage>,
        commitment: secp256k1::schnorr::Signature,
    ) -> Result<Vec<cashu::BlindSignature>> {
        debug!("HTTP call to post_swap_committed on {}", self.mint_url());
        let signatures = timed(
            self.request_timeout,
            self.main.swap(
                inputs
                    .into_iter()
                    .map(ecash::Proof::try_from)
                    .collect::<ecash::Result<_>>()?,
                outputs
                    .into_iter()
                    .map(ecash::BlindedMessage::try_from)
                    .collect::<ecash::Result<_>>()?,
                commitment,
            ),
        )
        .await?;
        Ok(signatures.into_iter().map(Into::into).collect())
    }

    async fn post_protest_swap(
        &self,
        req: &wire_swap::SwapProtestRequest,
    ) -> Result<ProtestOutcome<Vec<ecash::BlindSignature>>> {
        debug!("HTTP call to protest_swap on {}", self.mint_url());
        bounded_protest(PROTEST_TIMEOUT, self.main.protest_swap(req)).await
    }

    async fn post_melt_estimate_onchain(&self, amount: bitcoin::Amount) -> Result<MeltEstimation> {
        debug!(
            "HTTP call to post_melt_estimate_onchain on {}",
            self.mint_url()
        );
        let estimate = timed(
            self.request_timeout,
            self.main.onchain_melt_estimate(amount, None),
        )
        .await?;
        Ok(MeltEstimation {
            tx_vsize: estimate.tx_vsize,
            fee_rates: estimate
                .feerates
                .into_iter()
                .map(|fr| MeltFeeRateEstimate {
                    target_blocks: fr.target_blocks,
                    sat_per_vb: fr.sat_per_vb,
                })
                .collect(),
            melt_fee: estimate.melt_fee.to_sat(),
            melt_fee_ppk: estimate.melt_fee_ppk,
        })
    }

    async fn get_credit_exchange_fee_ppk(&self) -> Result<u64> {
        let config = timed(self.request_timeout, self.main.onchain_melt_config()).await?;
        Ok(config.credit_exchange_fee_ppk)
    }

    async fn post_melt_quote_onchain(
        &self,
        inputs: Vec<cashu::Proof>,
        amount: bitcoin::Amount,
        network_fee: bitcoin::Amount,
        melt_fee: bitcoin::Amount,
        credit_fee: bitcoin::Amount,
        address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
        alpha_pk: secp256k1::PublicKey,
        attestation: wire_attestation::IssuanceAttestation,
    ) -> Result<MeltQuoteResult> {
        timed(
            self.request_timeout,
            post_melt_quote_onchain_inner(
                &self.main,
                inputs,
                amount,
                network_fee,
                melt_fee,
                credit_fee,
                address,
                alpha_pk,
                attestation,
            ),
        )
        .await
    }

    async fn post_melt_onchain(
        &self,
        req: wire_melt::MeltOnchainRequest,
    ) -> Result<wire_melt::MeltOnchainResponse> {
        let url = self
            .mint_url()
            .join(TreasuryEp::MELT_ONCHAIN_V1_EXT)
            .expect("melt_onchain url error");
        debug!("HTTP call on sentinel to melt_onchain on {url}");

        let res = self.secondary.post(url).json(&req).send().await?;
        match res.error_for_status_ref() {
            Ok(_) => {
                let response: wire_melt::MeltOnchainResponse = res.json().await?;
                Ok(response)
            }
            Err(err) => {
                let status = err.status();
                let body = res.text().await.unwrap_or_default();

                tracing::error!(
                    "post_melt_onchain failed: status={:?}, body={}",
                    status,
                    body
                );

                Err(err.into())
            }
        }
    }

    async fn post_protest_melt(
        &self,
        req: &wire_melt::MeltProtestRequest,
    ) -> Result<ProtestOutcome<bitcoin::Txid>> {
        debug!("HTTP call to protest_melt on {}", self.mint_url());
        bounded_protest(PROTEST_TIMEOUT, self.main.protest_melt(req)).await
    }

    async fn post_mint_quote_onchain(
        &self,
        req: wire_mint::OnchainMintQuoteRequest,
    ) -> Result<wire_mint::OnchainMintQuoteResponse> {
        let url = self
            .mint_url()
            .join(TreasuryEp::MINTQUOTE_ONCHAIN_V1_EXT)
            .expect("mint_quote_onchain url error");
        debug!("HTTP call on sentinel to mint_quote_onchain on {url}");

        let res = self.secondary.post(url).json(&req).send().await?;
        match res.error_for_status_ref() {
            Ok(_) => {
                let response: wire_mint::OnchainMintQuoteResponse = res.json().await?;
                Ok(response)
            }
            Err(err) => {
                let status = err.status();
                let body = res.text().await.unwrap_or_default();

                tracing::error!(
                    "post_mint_quote_onchain failed: status={:?}, body={}",
                    status,
                    body
                );

                Err(err.into())
            }
        }
    }

    async fn post_mint_onchain(
        &self,
        req: wire_mint::OnchainMintRequest,
    ) -> Result<wire_mint::OnchainMintResponse> {
        let url = self
            .mint_url()
            .join(TreasuryEp::MINT_ONCHAIN_V1_EXT)
            .expect("mint_onchain url error");
        debug!("HTTP call on sentinel to mint_onchain on {url}");

        let res = self.secondary.post(url).json(&req).send().await?;
        match res.error_for_status_ref() {
            Ok(_) => {
                let response: wire_mint::OnchainMintResponse = res.json().await?;
                Ok(response)
            }
            Err(err) => {
                let status = err.status();
                let body = res.text().await.unwrap_or_default();

                tracing::error!(
                    "post_mint_onchain failed: status={:?}, body={}",
                    status,
                    body
                );

                Err(err.into())
            }
        }
    }

    async fn post_mint_onchain_reclaim(
        &self,
        req: wire_mint::OnchainMintReclaimRequest,
    ) -> Result<wire_mint::OnchainMintResponse> {
        let url = self
            .mint_url()
            .join(TreasuryEp::MINT_ONCHAIN_RECLAIM_V1_EXT)
            .expect("mint_onchain_reclaim url error");
        debug!("HTTP call to mint_onchain_reclaim on {url}");

        let res = self.secondary.post(url).json(&req).send().await?;
        Ok(res.error_for_status()?.json().await?)
    }

    async fn get_mint_onchain_quote_status(
        &self,
        qid: uuid::Uuid,
    ) -> Result<wire_mint::OnchainMintQuoteStatusResponse> {
        let path = TreasuryEp::MINTQUOTE_ONCHAIN_STATUS_V1_EXT.replace("{qid}", &qid.to_string());
        get_json(&self.secondary, self.mint_url().join(&path)).await
    }

    async fn get_mint_onchain_config(&self) -> Result<wire_mint::OnchainMintConfigResponse> {
        let url = self.mint_url().join(TreasuryEp::MINT_ONCHAIN_CONFIG_V1_EXT);
        get_json(&self.secondary, url).await
    }

    async fn post_protest_mint(
        &self,
        req: &wire_mint::MintProtestRequest,
    ) -> Result<ProtestOutcome<Vec<cashu::BlindSignature>>> {
        debug!("HTTP call to protest_mint on {}", self.mint_url());
        bounded_protest(PROTEST_TIMEOUT, self.main.protest_mint(req)).await
    }

    async fn post_attest_issuance(
        &self,
        request: wire_attestation::IssuanceAttestationRequest,
    ) -> Result<wire_attestation::IssuanceAttestation> {
        debug!(
            "HTTP call to post_attest_issuance on sentinel {}",
            self.main.mint_url()
        );
        Ok(timed(
            self.request_timeout,
            self.main.post_attest_issuance(&request),
        )
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn protest_timeout_outlasts_gateway_route_timeout() {
        const GATEWAY_PROTEST_ROUTE_TIMEOUT: Duration = Duration::from_secs(45);
        assert!(PROTEST_TIMEOUT > GATEWAY_PROTEST_ROUTE_TIMEOUT);
    }

    fn random_keyset() -> ecash::KeySet {
        let (_, keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        ecash::KeySet::from(keyset)
    }

    async fn keyset_server(
        keysets: Vec<ecash::KeySet>,
        hits: usize,
    ) -> (mockito::ServerGuard, mockito::Mock, HttpClientExt) {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body_from_request(move |req| {
                let id = req.path().rsplit('/').next().unwrap().to_owned();
                let served: Vec<_> = keysets
                    .iter()
                    .filter(|k| k.id.to_string() == id)
                    .cloned()
                    .map(cashu::KeySet::from)
                    .collect();
                serde_json::to_vec(&cashu::KeysResponse { keysets: served }).unwrap()
            })
            .expect(hits)
            .create_async()
            .await;
        let client = HttpClientExt::new(
            url::Url::parse(&server.url()).unwrap(),
            MintTimeouts::default(),
        );
        (server, mock, client)
    }

    #[tokio::test]
    async fn keysets_fetched_once_per_id() {
        let keysets = vec![random_keyset(), random_keyset()];
        let (_server, mock, client) = keyset_server(keysets.clone(), 2).await;
        for _ in 0..3 {
            for keyset in &keysets {
                assert_eq!(
                    client.get_mint_keyset(keyset.id).await.unwrap().id,
                    keyset.id
                );
            }
        }
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn keyset_mismatch_not_cached() {
        let genuine = random_keyset();
        let mut forged = genuine.clone();
        forged.keys = random_keyset().keys;
        let (_server, mock, client) = keyset_server(vec![forged], 2).await;
        for _ in 0..2 {
            let _ = client.get_mint_keyset(genuine.id).await;
        }
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn credit_exchange_fee_ppk_is_read_from_the_melt_config() {
        for (body, expected) in [
            (r#"{"melt_fee_ppk":5,"credit_exchange_fee_ppk":7}"#, 7),
            (r#"{"melt_fee_ppk":5}"#, 0),
        ] {
            let mut server = mockito::Server::new_async().await;
            let mock = server
                .mock("GET", mockito::Matcher::Any)
                .with_header("content-type", "application/json")
                .with_body(body)
                .expect(2)
                .create_async()
                .await;
            let http = HttpClientExt::new(
                url::Url::parse(&server.url()).unwrap(),
                MintTimeouts::default(),
            );
            let sentinel = SentinelClient::new(http.clone());
            assert_eq!(http.get_credit_exchange_fee_ppk().await.unwrap(), expected);
            assert_eq!(
                sentinel.get_credit_exchange_fee_ppk().await.unwrap(),
                expected
            );
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn post_melt_quote_onchain_accepts_only_the_asked_credit_fee() {
        let mint_keys = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let attestation = crate::pocket::test_utils::tests::mock_attestation();
        let address = bitcoin::Address::from_str("tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0")
            .expect("valid address");
        let (_, keyset) = bcr_common::core_tests::generate_random_ecash_keyset();
        for (quoted, asked, accepted) in [(3, 3, true), (3, 0, false)] {
            let mut server = mockito::Server::new_async().await;
            let mock = server
                .mock("POST", mockito::Matcher::Any)
                .with_header("content-type", "application/json")
                .with_body_from_request(move |request| {
                    let request: wire_melt::MeltQuoteOnchainRequest =
                        serde_json::from_slice(request.body().unwrap()).unwrap();
                    let body = wire_melt::MeltQuoteOnchainResponseBody {
                        quote: uuid::Uuid::new_v4(),
                        inputs: request.inputs,
                        address: request.address,
                        amount: request.amount,
                        network_fee: request.network_fee,
                        melt_fee: bitcoin::Amount::from_sat(1),
                        credit_fee: bitcoin::Amount::from_sat(quoted),
                        expiry: u64::MAX / 2,
                        wallet_key: request.wallet_key,
                    };
                    let (content, commitment) =
                        bcr_common::core::signature::serialize_n_schnorr_sign_borsh_msg(
                            &body, &mint_keys,
                        )
                        .unwrap();
                    serde_json::to_vec(&wire_melt::MeltQuoteOnchainResponse {
                        content,
                        commitment,
                    })
                    .unwrap()
                })
                .expect(1)
                .create_async()
                .await;
            let client = HttpClientExt::new(
                url::Url::parse(&server.url()).unwrap(),
                MintTimeouts::default(),
            );
            let inputs = bcr_common::core_tests::generate_random_ecash_proofs(
                &keyset,
                &[cashu::Amount::from(8u64)],
            );
            let result = client
                .post_melt_quote_onchain(
                    inputs,
                    bitcoin::Amount::from_sat(100),
                    bitcoin::Amount::from_sat(10),
                    bitcoin::Amount::from_sat(1),
                    bitcoin::Amount::from_sat(asked),
                    address.clone(),
                    mint_keys.public_key(),
                    attestation.clone(),
                )
                .await;
            mock.assert_async().await;
            assert_eq!(result.is_ok(), accepted);
        }
    }

    #[tokio::test]
    async fn unanswered_protest_times_out_as_unavailable() {
        let result = bounded_protest::<()>(Duration::from_millis(1), std::future::pending()).await;
        assert!(
            matches!(result, Err(Error::MintClientServiceUnavailable(_))),
            "{result:?}"
        );
    }

    fn valid_response_body() -> wire_melt::MeltQuoteOnchainResponseBody {
        let ephemeral = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let wallet_key = cashu::PublicKey::from(secp256k1::PublicKey::from_keypair(&ephemeral));
        wire_melt::MeltQuoteOnchainResponseBody {
            quote: uuid::Uuid::new_v4(),
            inputs: wire_attestation::AttestedFingerprints {
                inputs: vec![],
                attestation: crate::pocket::test_utils::tests::mock_attestation(),
            },
            address: bitcoin::Address::from_str("tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0")
                .expect("valid address"),
            amount: bitcoin::Amount::from_sat(100),
            network_fee: bitcoin::Amount::from_sat(10),
            melt_fee: bitcoin::Amount::from_sat(1),
            credit_fee: bitcoin::Amount::ZERO,
            expiry: 1_000_000,
            wallet_key: *wallet_key,
        }
    }

    #[test]
    fn validate_melt_quote_response_accepts_matching_quote() {
        let body = valid_response_body();
        assert!(
            validate_melt_quote_response(
                &body,
                bitcoin::Amount::from_sat(100),
                bitcoin::Amount::from_sat(10),
                bitcoin::Amount::from_sat(1),
                bitcoin::Amount::ZERO,
                999_000,
            )
            .is_ok()
        );
    }

    #[test]
    fn validate_melt_quote_response_rejects_amount_mismatch() {
        let body = valid_response_body();
        let result = validate_melt_quote_response(
            &body,
            bitcoin::Amount::from_sat(101),
            bitcoin::Amount::from_sat(10),
            bitcoin::Amount::from_sat(1),
            bitcoin::Amount::ZERO,
            999_000,
        );
        assert!(matches!(result, Err(Error::MeltQuoteMismatch)));
    }

    #[test]
    fn validate_melt_quote_response_rejects_network_fee_mismatch() {
        let body = valid_response_body();
        let result = validate_melt_quote_response(
            &body,
            bitcoin::Amount::from_sat(100),
            bitcoin::Amount::from_sat(11),
            bitcoin::Amount::from_sat(1),
            bitcoin::Amount::ZERO,
            999_000,
        );
        assert!(matches!(result, Err(Error::MeltQuoteMismatch)));
    }

    #[test]
    fn validate_melt_quote_response_rejects_melt_fee_mismatch() {
        let body = valid_response_body();
        for expected in [0, 2] {
            let result = validate_melt_quote_response(
                &body,
                bitcoin::Amount::from_sat(100),
                bitcoin::Amount::from_sat(10),
                bitcoin::Amount::from_sat(expected),
                bitcoin::Amount::ZERO,
                999_000,
            );
            assert!(matches!(result, Err(Error::MeltQuoteMismatch)));
        }
    }

    #[test]
    fn validate_melt_quote_response_checks_credit_fee() {
        let mut body = valid_response_body();
        body.credit_fee = bitcoin::Amount::from_sat(3);
        for (expected, ok) in [(3, true), (0, false), (2, false), (4, false)] {
            let result = validate_melt_quote_response(
                &body,
                bitcoin::Amount::from_sat(100),
                bitcoin::Amount::from_sat(10),
                bitcoin::Amount::from_sat(1),
                bitcoin::Amount::from_sat(expected),
                999_000,
            );
            assert_eq!(result.is_ok(), ok);
        }
    }

    #[test]
    fn validate_melt_quote_response_rejects_expiry_inside_margin() {
        let body = valid_response_body();
        let now = body.expiry - MELT_QUOTE_EXPIRY_MARGIN_SECS + 1;
        let result = validate_melt_quote_response(
            &body,
            bitcoin::Amount::from_sat(100),
            bitcoin::Amount::from_sat(10),
            bitcoin::Amount::from_sat(1),
            bitcoin::Amount::ZERO,
            now,
        );
        assert!(matches!(result, Err(Error::MeltQuoteMismatch)));
    }

    #[test]
    fn validate_melt_quote_response_rejects_expiry_at_exact_margin() {
        let body = valid_response_body();
        let now = body.expiry - MELT_QUOTE_EXPIRY_MARGIN_SECS;
        let result = validate_melt_quote_response(
            &body,
            bitcoin::Amount::from_sat(100),
            bitcoin::Amount::from_sat(10),
            bitcoin::Amount::from_sat(1),
            bitcoin::Amount::ZERO,
            now,
        );
        assert!(matches!(result, Err(Error::MeltQuoteMismatch)));
    }

    #[test]
    fn validate_melt_quote_response_accepts_expiry_just_outside_margin() {
        let body = valid_response_body();
        let now = body.expiry - MELT_QUOTE_EXPIRY_MARGIN_SECS - 1;
        let result = validate_melt_quote_response(
            &body,
            bitcoin::Amount::from_sat(100),
            bitcoin::Amount::from_sat(10),
            bitcoin::Amount::from_sat(1),
            bitcoin::Amount::ZERO,
            now,
        );
        assert!(result.is_ok());
    }
}
