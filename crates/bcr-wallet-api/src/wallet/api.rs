use crate::{
    ClowderMintConnector,
    error::{Error, Result},
    events::WalletEventKind,
    pocket::{
        RandomBetaProvider,
        unit::{MeltProtestResult, ProtestResult},
    },
    types::{MintSummary, PaymentSummary, WalletConfig},
    wallet::{
        NostrListener, NostrReceiver,
        types::{
            PayReference, SwapConfig, WalletBalances, WalletInfo, WalletPaymentType,
            WalletProtestResult,
        },
        util,
    },
};
use async_trait::async_trait;
use bcr_common::{
    cashu::{self, Amount, CurrencyUnit, ProofsMethods, nut00 as cdk00},
    cdk_common::wallet::TransactionDirection,
    core::NodeId,
    ecash::{self, KeySet},
    wallet::{BitcrTokenV5, Token},
    wire::{clowder as wire_clowder, mint as wire_mint},
};
use bcr_wallet_core::{
    SendSync,
    event::{ContactPaymentRequestPayload, EventEnvelope, PaymentRequestActionKind},
    types::{
        MeltEstimation, MintQuote, PaymentRequest, PaymentRequestActionOrigin,
        PaymentRequestDirection, PaymentRequestState, PaymentRequestTransition,
        PaymentRequestTransitionOutcome, PaymentResultCallback, PaymentType, Transaction,
        TransactionFees, TransactionStatus, WalletBeta,
    },
    util::to_mint_url,
};
use bcr_wallet_persistence::{MigrationJournalHeader, MigrationJournalState};
use bcr_wallet_transport::NostrEventChannel;
use bitcoin::{base58, secp256k1};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use nostr::{event::EventId, types::RelayUrl};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait WalletApi: SendSync {
    fn config(&self) -> Result<WalletConfig>;
    fn info(&self) -> WalletInfo;
    fn name(&self) -> String;
    fn node_id(&self) -> NodeId;
    fn id(&self) -> String;
    fn mint_url(&self) -> url::Url;
    fn clowder_node_id(&self) -> NodeId;
    async fn estimate_melt(&self, amount: bitcoin::Amount) -> Result<MeltEstimation>;
    async fn prepare_melt(
        &self,
        amount: bitcoin::Amount,
        network_fee: bitcoin::Amount,
        melt_fee: bitcoin::Amount,
        address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
        description: Option<String>,
    ) -> Result<PaymentSummary>;
    async fn check_received_payment(
        &self,
        max_wait: core::time::Duration,
        p_id: Uuid,
        cancel_token: CancellationToken,
        result_callback: PaymentResultCallback,
    ) -> Result<()>;
    async fn balance(&self) -> Result<WalletBalances>;
    async fn is_wallet_mint_rabid(&self) -> Result<bool>;
    async fn is_wallet_mint_offline(&self) -> Result<bool>;
    async fn mint_substitute(&self) -> Result<Option<wire_clowder::ConnectedMintResponse>>;
    async fn pay(&self, p_id: Uuid, tstamp: u64) -> Result<(Uuid, Option<Token>)>;
    async fn mint(&self, amount: Option<bitcoin::Amount>) -> Result<MintSummary>;
    async fn check_pending_mints(&self) -> Result<Vec<Uuid>>;
    async fn reclaim_mint(&self, quote_id: Uuid) -> Result<Uuid>;
    async fn mint_quotes(&self) -> Result<Vec<MintQuote>>;
    async fn mint_quote_status(
        &self,
        quote_id: Uuid,
    ) -> Result<wire_mint::OnchainMintQuoteStatusResponse>;
    async fn mint_config(&self) -> Result<wire_mint::OnchainMintConfigResponse>;
    async fn check_pending_commitments(&self) -> Result<()>;
    async fn protest_mint(&self, quote_id: Uuid) -> Result<WalletProtestResult>;
    async fn protest_swap(
        &self,
        commitment_sig: bitcoin::secp256k1::schnorr::Signature,
    ) -> Result<WalletProtestResult>;
    async fn protest_melt(&self, quote_id: Uuid) -> Result<WalletProtestResult>;
    async fn check_pending_melt_commitments(&self) -> Result<()>;
    async fn exchange_to_substitute(&self, substitute_url: url::Url) -> Result<WalletConfig>;
    async fn rebuild(&self, cfg: WalletConfig) -> Result<Arc<RwLock<Self>>>
    where
        Self: Sized;
    async fn finish_migration(&self) -> Result<()>;
    async fn has_migration_entries(&self) -> Result<bool>;
    async fn receive_proofs(
        &self,
        proofs: Vec<cdk00::Proof>,
        unit: CurrencyUnit,
        mint: url::Url,
        tstamp: u64,
        memo: Option<String>,
        payment_type: PaymentType,
        status: TransactionStatus,
        payment_request_id: Option<Uuid>,
        contact_node_id: Option<NodeId>,
        nostr_event_id: Option<EventId>,
    ) -> Result<Uuid>;
    async fn prepare_pay_by_token(
        &self,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
    ) -> Result<PaymentSummary>;
    async fn prepare_pay_to_contact(
        &self,
        contact_id: Uuid,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
    ) -> Result<PaymentSummary>;
    async fn prepare_pay_to_node_id(
        &self,
        node_id: NodeId,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
    ) -> Result<PaymentSummary>;
    async fn offline_pay_by_token(
        &self,
        request_id: Uuid,
        unit: CurrencyUnit,
        fees: TransactionFees,
        memo: Option<String>,
        now: u64,
    ) -> Result<(Uuid, Option<Token>)>;
    async fn is_nostr_connected(&self) -> bool;
    async fn start_nostr_listener(&self, handed_over: Option<NostrReceiver>);
    fn take_nostr_listener(&self) -> Option<NostrListener>;
    async fn fetch_nostr_relays(
        &self,
        npub: nostr::key::PublicKey,
        relays: Vec<RelayUrl>,
    ) -> Vec<RelayUrl>;
    async fn delete(&self) -> Result<()>;
    fn rename(&mut self, new_name: String);
    async fn create_shareable_remote_payment_request(
        &self,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
    ) -> Result<(Uuid, String)>;
    async fn prepare_pay_shared_payment_request(
        &self,
        payment_req: String,
    ) -> Result<PaymentSummary>;
    async fn request_payment_from_contact(
        &self,
        contact_id: Uuid,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
        deadline: Option<u64>,
    ) -> Result<Uuid>;
    async fn request_payment_from_node_id(
        &self,
        node_id: NodeId,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
        deadline: Option<u64>,
    ) -> Result<Uuid>;
    fn nostr_event_channel(&self) -> NostrEventChannel;
    async fn list_payment_requests(
        &self,
        direction: PaymentRequestDirection,
        states: Vec<PaymentRequestState>,
    ) -> Result<Vec<PaymentRequest>>;
    async fn get_payment_request(&self, payment_req_id: Uuid) -> Result<Option<PaymentRequest>>;
    async fn add_payment_request(
        &self,
        pending_incoming_payment_request: PaymentRequest,
    ) -> Result<()>;
    async fn prepare_pay_payment_request(&self, payment_req_id: Uuid) -> Result<PaymentSummary>;
    async fn reject_payment_request(&self, payment_req_id: Uuid) -> Result<()>;
    async fn cancel_payment_request(&self, payment_req_id: Uuid) -> Result<()>;
    async fn mark_payment_request_as_paid(
        &self,
        payment_req_id: Uuid,
        tx_id: Uuid,
        payer: NodeId,
        origin: PaymentRequestActionOrigin,
    ) -> Result<()>;
}

#[async_trait]
impl WalletApi for super::Wallet {
    fn config(&self) -> Result<WalletConfig> {
        Ok(WalletConfig {
            wallet_id: self.id.clone(),
            name: self.name.clone(),
            network: self.network,
            unit: self.unit(),
            mint: self.client.mint_url().to_owned(),
            mint_keyset_infos: self.mint_keyset_infos.clone(),
            clowder_id: self.clowder_id,
            pub_key: self.pub_key,
            betas: self.betas(),
            nostr_relays: self.nostr_transport.relays().to_owned(),
        })
    }

    fn info(&self) -> WalletInfo {
        WalletInfo {
            name: self.name.clone(),
            node_id: self.node_id(),
            network: self.network,
            default_mint_url: self.client.mint_url().to_owned(),
            nostr_relays: self.nostr_transport.relays().to_owned(),
            betas: self.betas(),
        }
    }

    fn node_id(&self) -> NodeId {
        NodeId::new(self.pub_key, self.network)
    }

    fn name(&self) -> String {
        self.name.clone()
    }

    fn id(&self) -> String {
        self.id.clone()
    }

    fn mint_url(&self) -> url::Url {
        self.client.mint_url().to_owned()
    }

    async fn estimate_melt(&self, amount: bitcoin::Amount) -> Result<MeltEstimation> {
        let res = self.client.post_melt_estimate_onchain(amount).await?;
        Ok(res)
    }

    async fn prepare_melt(
        &self,
        amount: bitcoin::Amount,
        network_fee: bitcoin::Amount,
        melt_fee: bitcoin::Amount,
        address: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
        description: Option<String>,
    ) -> Result<PaymentSummary> {
        let infos = self.get_wallet_mint_keyset_infos().await?;
        let credit_fee_ppk = self.client.get_credit_exchange_fee_ppk().await?;

        let m_summary = self
            .pockets
            .default_slot()
            .pocket
            .prepare_onchain_melt(
                address.assume_checked().to_string(),
                amount.to_sat(),
                network_fee.to_sat(),
                melt_fee.to_sat(),
                credit_fee_ppk,
                &infos,
                self.client.clone(),
                self.swap_config(),
            )
            .await?;
        let summary = PaymentSummary::from(m_summary);
        let pref = PayReference {
            request_id: summary.request_id,
            unit: summary.unit.clone(),
            fees: summary.fees,
            ptype: WalletPaymentType::OnChain,
            memo: description,
        };
        self.current_payments.insert(pref.request_id, pref);
        Ok(summary)
    }

    async fn check_received_payment(
        &self,
        max_wait: core::time::Duration,
        p_id: Uuid,
        cancel_token: CancellationToken,
        result_callback: PaymentResultCallback,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + max_wait;

        loop {
            let paid = self.payment_request_paid.notified();
            tokio::pin!(paid);
            paid.as_mut().enable();
            match self.payment_request_repo.get_payment_request(p_id).await {
                Ok(Some(req)) => {
                    if let PaymentRequestState::Paid { tx_id } = req.state {
                        result_callback(Some(tx_id));
                        return Ok(());
                    }
                }
                Ok(None) => {
                    tracing::debug!("check_received_payment: no such payment request: {p_id}");
                    result_callback(None);
                    return Ok(());
                }
                Err(e) => {
                    tracing::error!(
                        "check_received_payment: error reading payment request {p_id}: {e}"
                    );
                }
            }

            tokio::select! {
                _ = cancel_token.cancelled() => {
                    tracing::info!("check_received_payment cancelled: {p_id}");
                    result_callback(None);
                    return Ok(());
                },
                _ = tokio::time::sleep_until(deadline) => {
                    tracing::warn!("check_received_payment timed out: {p_id}");
                    result_callback(None);
                    return Ok(());
                },
                _ = paid => {},
            }
        }
    }

    async fn pay(&self, p_id: Uuid, now: u64) -> Result<(Uuid, Option<Token>)> {
        let Some(p_ref) = self.current_payments.take(p_id) else {
            tracing::error!("wallet: No prepared payment found for {p_id}");
            return Err(Error::NoPrepareRef(p_id));
        };
        let infos = self.get_wallet_mint_keyset_infos().await?;
        let PayReference {
            request_id,
            unit,
            fees,
            ptype,
            memo,
        } = p_ref;
        self.pockets.get(&unit)?;
        match ptype {
            WalletPaymentType::Token => {
                // Handle Wallet Mint Offline Case
                match self.is_wallet_mint_offline().await {
                    Ok(is_offline) => {
                        if is_offline {
                            return self
                                .offline_pay_by_token(request_id, unit, fees, memo, now)
                                .await;
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            "Pay by Token: Error during online check - attempting without offline mode: {e}"
                        );
                    }
                };

                let (proofs, token, _reservation) = {
                    let (p, reservation) = self
                        .pockets
                        .default_slot()
                        .pocket
                        .send_proofs(request_id, &infos, self.client.clone(), self.swap_config())
                        .await?;
                    let mut token = BitcrTokenV5::new(
                        self.clowder_node_id(),
                        self.unit(),
                        p.values()
                            .cloned()
                            .map(ecash::Proof::try_from)
                            .collect::<ecash::Result<_>>()?,
                    )
                    .with_mint_url(to_mint_url(self.client.mint_url()).to_string());
                    if let Some(ref m) = memo {
                        token = token.with_memo(m.to_string());
                    }
                    (p, Token::BitcrV5(token), reservation)
                };
                let (ys, proofs): (Vec<cashu::PublicKey>, Vec<cashu::Proof>) =
                    proofs.into_iter().unzip();
                let amount = proofs.total_amount()?;

                let partial_tx = Transaction {
                    id: Uuid::new_v4(),
                    mint_url: to_mint_url(self.client.mint_url()),
                    fees,
                    direction: TransactionDirection::Outgoing,
                    memo,
                    tstamp: now,
                    unit: unit.clone(),
                    ys,
                    amount,
                    quote_id: None,
                    payment_request_id: None,
                    payment_type: PaymentType::Token,
                    status: TransactionStatus::Pending,
                    btc_tx_id: None,
                    nostr_event_id: None,
                    contact_node_id: None,
                    linked_txs: vec![],
                };
                let tx_id = self.store_tx(partial_tx).await?;
                Ok((tx_id, Some(token)))
            }
            WalletPaymentType::OnChain => {
                let (btc_tx_id, melt_quote_id, proofs, _reservation) = self
                    .pockets
                    .default_slot()
                    .pocket
                    .pay_onchain_melt(request_id, self.client.clone())
                    .await?;
                let (ys, proofs): (Vec<cashu::PublicKey>, Vec<cashu::Proof>) =
                    proofs.into_iter().unzip();
                let amount = onchain_sent_amount(proofs.total_amount()?, &fees)?;

                let partial_tx = Transaction {
                    id: Uuid::new_v4(),
                    mint_url: to_mint_url(self.client.mint_url()),
                    fees,
                    direction: TransactionDirection::Outgoing,
                    memo,
                    tstamp: now,
                    unit: unit.clone(),
                    ys,
                    amount,
                    quote_id: Some(melt_quote_id),
                    payment_type: PaymentType::OnChain,
                    status: TransactionStatus::Settled,
                    btc_tx_id: Some(btc_tx_id),
                    nostr_event_id: None,
                    contact_node_id: None,
                    payment_request_id: None,
                    linked_txs: vec![],
                };
                let tx_id = self.store_tx(partial_tx).await?;
                Ok((tx_id, None))
            }
            WalletPaymentType::PaymentRequest {
                node_id,
                payment_request_id,
            } => {
                let relays = self.resolve_relays_for_node(&node_id).await;

                let (proofs, _reservation) = self
                    .pockets
                    .default_slot()
                    .pocket
                    .send_proofs(request_id, &infos, self.client.clone(), self.swap_config())
                    .await?;
                let (ys, proofs): (Vec<cashu::PublicKey>, Vec<cashu::Proof>) =
                    proofs.into_iter().unzip();
                let amount = proofs.total_amount()?;

                let partial_tx = Transaction {
                    id: Uuid::new_v4(),
                    mint_url: to_mint_url(self.client.mint_url()),
                    fees,
                    direction: TransactionDirection::Outgoing,
                    memo,
                    tstamp: now,
                    unit: unit.clone(),
                    ys,
                    amount,
                    payment_type: if payment_request_id.is_some() {
                        PaymentType::PaymentRequest
                    } else {
                        PaymentType::Contact
                    },
                    status: TransactionStatus::Pending,
                    payment_request_id,
                    btc_tx_id: None,
                    quote_id: None,
                    nostr_event_id: None,
                    contact_node_id: Some(node_id.clone()),
                    linked_txs: vec![],
                };
                let tx_id = self
                    .pay_to_node_id(&node_id, relays, proofs, payment_request_id, partial_tx)
                    .await?;
                if let Some(p_req_id) = payment_request_id {
                    match self
                        .mark_payment_request_as_paid(
                            p_req_id,
                            tx_id,
                            self.node_id(),
                            PaymentRequestActionOrigin::Local,
                        )
                        .await
                    {
                        Ok(()) => {}
                        Err(Error::PaymentRequestNotFound(_)) => {
                            tracing::debug!(
                                "Payment request {p_req_id} not persisted locally, nothing to mark paid"
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Could not mark payment request {p_req_id} as paid after successful payment: {e}"
                            );
                        }
                    }
                }
                Ok((tx_id, None))
            }
        }
    }

    async fn mint(&self, amount: Option<bitcoin::Amount>) -> Result<MintSummary> {
        let amount = match amount {
            Some(amount) => amount,
            None => self.mint_config().await?.min_mint_threshold,
        };
        let keysets_info = self.get_wallet_mint_keyset_infos().await?;
        let summary = self
            .pockets
            .default_slot()
            .pocket
            .mint_onchain(amount, &keysets_info, self.client.clone())
            .await?;
        Ok(summary)
    }

    async fn check_pending_mints(&self) -> Result<Vec<Uuid>> {
        let mut res = Vec::new();
        let pending_mints_result = self
            .pockets
            .default_slot()
            .pocket
            .check_pending_mints(self.client.clone())
            .await?;

        for (qid, mint_result) in pending_mints_result {
            let tx_id = self.store_tx(self.mint_tx(qid, qid, mint_result)).await?;
            res.push(tx_id);
        }
        Ok(res)
    }

    async fn reclaim_mint(&self, quote_id: Uuid) -> Result<Uuid> {
        let keysets_info = self.get_wallet_mint_keyset_infos().await?;
        let reclaimed = self
            .pockets
            .default_slot()
            .pocket
            .reclaim_mint(quote_id, &keysets_info, self.client.clone())
            .await?;
        let tx = self.mint_tx(Uuid::new_v4(), quote_id, reclaimed);
        self.store_tx(tx).await
    }

    async fn mint_quotes(&self) -> Result<Vec<MintQuote>> {
        self.pockets.default_slot().pocket.mint_quotes().await
    }

    async fn mint_quote_status(
        &self,
        quote_id: Uuid,
    ) -> Result<wire_mint::OnchainMintQuoteStatusResponse> {
        Ok(self.client.get_mint_onchain_quote_status(quote_id).await?)
    }

    async fn mint_config(&self) -> Result<wire_mint::OnchainMintConfigResponse> {
        let mut config = self.client.get_mint_onchain_config().await?;
        let threshold = bitcoin::Amount::from_sat(crate::AppState::MINT_THRESHOLD_SAT);
        config.min_mint_threshold = config.min_mint_threshold.max(threshold);
        Ok(config)
    }

    async fn check_pending_commitments(&self) -> Result<()> {
        let now = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        let mut first_error = None;
        for (unit, slot) in self.pockets.iter() {
            let result: Result<()> = async {
                let received = slot
                    .pocket
                    .check_pending_commitments(now, self.client.clone())
                    .await?;
                for (tx, commitment) in received {
                    if !self.has_tx(tx.id).await? {
                        self.store_tx(tx).await?;
                    }
                    slot.pocket.delete_swap_commitment(commitment).await;
                }
                Ok(())
            }
            .await;

            if let Err(e) = result {
                tracing::error!("Error checking pending commitments for pocket {unit}: {e}");
                first_error.get_or_insert(e);
            }
        }

        first_error.map_or(Ok(()), Err)
    }

    async fn protest_mint(&self, quote_id: Uuid) -> Result<WalletProtestResult> {
        let ProtestResult { status, result } = self
            .pockets
            .default_slot()
            .pocket
            .protest_mint(quote_id, self.client.clone())
            .await?;

        if let Some((amount, ref ys)) = result {
            let now = time::OffsetDateTime::now_utc();
            let tx = Transaction {
                id: Uuid::new_v4(),
                mint_url: to_mint_url(self.client.mint_url()),
                fees: TransactionFees::default(),
                direction: TransactionDirection::Incoming,
                memo: Some("Mint protest resolved".to_string()),
                tstamp: now.unix_timestamp() as u64,
                unit: self.unit(),
                ys: ys.clone(),
                amount,
                status: TransactionStatus::Settled,
                payment_type: PaymentType::OnChain,
                quote_id: Some(quote_id),
                nostr_event_id: None,
                btc_tx_id: None,
                contact_node_id: None,
                payment_request_id: None,
                linked_txs: vec![],
            };
            self.store_tx(tx).await?;
        }

        Ok(WalletProtestResult { status, result })
    }

    async fn protest_swap(
        &self,
        commitment_sig: bitcoin::secp256k1::schnorr::Signature,
    ) -> Result<WalletProtestResult> {
        let mut owner = None;
        for (unit, slot) in self.pockets.iter() {
            if slot.pocket.has_commitment(commitment_sig).await? {
                owner = Some((unit, slot));
                break;
            }
        }

        let Some((unit, slot)) = owner else {
            return Err(bcr_wallet_persistence::error::Error::Custom(format!(
                "commitment not found: {commitment_sig}"
            ))
            .into());
        };

        let ProtestResult { status, result } = slot
            .pocket
            .protest_swap(commitment_sig, self.client.clone())
            .await?;

        if let Some((amount, ref ys)) = result {
            let now = time::OffsetDateTime::now_utc();
            let tx = Transaction {
                id: Uuid::new_v4(),
                mint_url: to_mint_url(self.client.mint_url()),
                fees: TransactionFees::default(),
                direction: TransactionDirection::Incoming,
                memo: Some("Swap protest resolved".to_string()),
                tstamp: now.unix_timestamp() as u64,
                unit: unit.clone(),
                ys: ys.clone(),
                payment_type: PaymentType::Swap,
                status: TransactionStatus::Settled,
                amount,
                quote_id: None,
                nostr_event_id: None,
                btc_tx_id: None,
                contact_node_id: None,
                payment_request_id: None,
                linked_txs: vec![],
            };
            self.store_tx(tx).await?;
        }

        Ok(WalletProtestResult { status, result })
    }

    async fn protest_melt(&self, quote_id: Uuid) -> Result<WalletProtestResult> {
        let MeltProtestResult {
            base: ProtestResult { status, result },
            fees,
            txid,
        } = self
            .pockets
            .default_slot()
            .pocket
            .protest_melt(quote_id)
            .await?;

        let already_recorded = self
            .tx_repo
            .list_txs()
            .await?
            .iter()
            .any(|tx| tx.quote_id == Some(quote_id) && tx.btc_tx_id.is_some());
        if let Some((amount, ref ys)) = result
            && !already_recorded
        {
            let now = time::OffsetDateTime::now_utc();

            let tx = Transaction {
                id: Uuid::new_v4(),
                mint_url: to_mint_url(self.client.mint_url()),
                fees,
                direction: TransactionDirection::Outgoing,
                memo: Some("Melt protest resolved".to_string()),
                tstamp: now.unix_timestamp() as u64,
                unit: self.unit(),
                ys: ys.clone(),
                payment_type: PaymentType::OnChain,
                status: TransactionStatus::Settled,
                amount,
                quote_id: Some(quote_id),
                nostr_event_id: None,
                btc_tx_id: txid,
                contact_node_id: None,
                payment_request_id: None,
                linked_txs: vec![],
            };
            self.store_tx(tx).await?;
        }

        Ok(WalletProtestResult { status, result })
    }

    async fn check_pending_melt_commitments(&self) -> Result<()> {
        const PROTEST_WINDOW_SECS: u64 = 3600;
        let now_ts = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        let commitments = self
            .pockets
            .default_slot()
            .pocket
            .list_melt_commitments()
            .await?;
        tracing::debug!(
            "check pending melt commitments for {} entries",
            commitments.len()
        );
        for (quote_id, expiry) in commitments {
            if expiry.saturating_sub(now_ts) > PROTEST_WINDOW_SECS {
                continue;
            }
            match self.protest_melt(quote_id).await {
                Ok(_) => {}
                Err(e) => tracing::warn!("melt protest for {quote_id} failed: {e}"),
            }
        }
        Ok(())
    }

    async fn receive_proofs(
        &self,
        proofs: Vec<cashu::Proof>,
        unit: CurrencyUnit,
        mint: url::Url,
        tstamp: u64,
        memo: Option<String>,
        payment_type: PaymentType,
        status: TransactionStatus,
        payment_request_id: Option<Uuid>,
        contact_node_id: Option<NodeId>,
        nostr_event_id: Option<EventId>,
    ) -> Result<Uuid> {
        let (intermint_infos, local_alpha_keysets_info) =
            self.get_clowder_path_and_keysets_info(mint.clone()).await?;
        self._receive_proofs(
            &local_alpha_keysets_info,
            proofs,
            unit,
            mint,
            intermint_infos,
            tstamp,
            memo,
            payment_type,
            status,
            payment_request_id,
            contact_node_id,
            nostr_event_id,
        )
        .await
    }

    async fn balance(&self) -> Result<WalletBalances> {
        Self::balance(self).await
    }

    async fn is_wallet_mint_rabid(&self) -> Result<bool> {
        self.beta_majority(|status| {
            matches!(
                status,
                wire_clowder::SimpleAlphaState::Rabid(..)
                    | wire_clowder::SimpleAlphaState::ConfiscatedRabid(..)
            )
        })
        .await
    }

    async fn is_wallet_mint_offline(&self) -> Result<bool> {
        self.beta_majority(|status| matches!(status, wire_clowder::SimpleAlphaState::Offline(..)))
            .await
    }

    async fn mint_substitute(&self) -> Result<Option<wire_clowder::ConnectedMintResponse>> {
        let mint_id = self.clowder_id;
        let voters = self.beta_voters();
        let threshold = voters.len() / 2;
        let mut futures = FuturesUnordered::new();

        for beta_client in voters {
            futures.push(async move {
                Ok::<_, Error>(beta_client.get_alpha_substitute(mint_id).await?)
            });
        }

        let mut substitute_counts = HashMap::<(secp256k1::PublicKey, url::Url), usize>::new();

        let mut last_err = None;
        while let Some(vote) = futures.next().await {
            let substitute = match vote {
                Ok(substitute) => substitute,
                Err(e) => {
                    tracing::warn!("Beta could not name a substitute: {e}");
                    last_err = Some(e);
                    continue;
                }
            };
            let count = substitute_counts
                .entry((substitute.node_id, substitute.mint.clone()))
                .or_default();
            *count += 1;

            if *count > threshold {
                return Ok(Some(substitute));
            }
        }

        last_err.map_or(Ok(None), Err)
    }

    fn clowder_node_id(&self) -> NodeId {
        NodeId::new(self.clowder_id, self.network)
    }

    async fn exchange_to_substitute(&self, substitute_url: url::Url) -> Result<WalletConfig> {
        let outage = self
            .pockets
            .default_slot()
            .journal
            .load()
            .await?
            .into_values()
            .find(|e| e.header.alpha_id == self.clowder_id);
        let mut header = match outage {
            Some(entry) => entry.header,
            None => self.migration_header(substitute_url.clone()).await?,
        };
        let mut substitute = (self.client_factory)(header.substitute_url.clone());
        let substitute_kids: HashSet<ecash::Id> = util::keyset_infos(substitute.as_ref())
            .await?
            .into_keys()
            .collect();
        let entries: Vec<_> = self
            .pockets
            .default_slot()
            .pocket
            .retain_migratable_proofs(&substitute_kids)
            .await?
            .into_iter()
            .map(|y| (y, cashu::SecretKey::generate()))
            .collect();
        if !entries.is_empty() {
            self.pockets
                .default_slot()
                .journal
                .put(header.clone(), entries)
                .await?;
        }

        tracing::info!("Exchanging proofs offline");
        let mut reheaded = false;
        let (exchanged_ys, exchanged_proofs) = loop {
            let mut journal: Vec<_> = self
                .pockets
                .default_slot()
                .journal
                .load()
                .await?
                .into_iter()
                .filter(|(_, e)| e.header == header)
                .collect();
            journal.sort_by_key(|(y, _)| *y);
            let swapped = journal
                .iter()
                .any(|(_, e)| e.state == MigrationJournalState::Swapped);

            let mut exchanged_ys = Vec::new();
            let mut exchanged_proofs = Vec::new();
            let mut unexchanged = 0;
            let mut maybe_received = false;
            for (y, entry) in journal {
                match entry.state {
                    MigrationJournalState::Pending => {}
                    MigrationJournalState::Exchanged(beta_proofs) => {
                        exchanged_proofs.extend(util::unlock_offline_exchanged(
                            beta_proofs,
                            &[entry.proof.secret],
                            &entry.exchange_key,
                            &header.substitute_clowder_id,
                            0,
                        )?);
                        exchanged_ys.push(y);
                        continue;
                    }
                    MigrationJournalState::Swapped
                    | MigrationJournalState::Held
                    | MigrationJournalState::Reclaimed(_) => continue,
                }
                match self
                    .exchange_journaled(
                        self.pockets.default_slot(),
                        substitute.as_ref(),
                        &header,
                        y,
                        entry,
                    )
                    .await
                {
                    Ok(unlocked) => {
                        exchanged_proofs.extend(unlocked);
                        exchanged_ys.push(y);
                    }
                    Err(e) => {
                        tracing::error!(
                            "Could not exchange proof {y:?} during pocket migration: {e}"
                        );
                        maybe_received |= e.may_have_been_received();
                        unexchanged += 1;
                    }
                }
            }
            if unexchanged == 0 {
                break (exchanged_ys, exchanged_proofs);
            }
            if reheaded || maybe_received {
                return Err(Error::MigrationIncomplete(unexchanged));
            }
            let fresh = if exchanged_ys.is_empty() && !swapped {
                self.migration_header(substitute_url.clone()).await?
            } else {
                MigrationJournalHeader {
                    evidence_digest: Self::alpha_evidence(substitute.as_ref(), self.clowder_id)
                        .await?,
                    ..header.clone()
                }
            };
            if fresh == header {
                return Err(Error::MigrationIncomplete(unexchanged));
            }
            self.pockets
                .default_slot()
                .journal
                .rehead(header.clone(), fresh.clone())
                .await?;
            if fresh.substitute_url == header.substitute_url {
                tracing::info!("migration evidence changed at {}", fresh.substitute_url);
            } else {
                tracing::info!(
                    "migration substitute changed from {} to {}",
                    header.substitute_url,
                    fresh.substitute_url
                );
                substitute = (self.client_factory)(fresh.substitute_url.clone());
            }
            header = fresh;
            reheaded = true;
        };

        let keysets_info = util::keyset_infos(substitute.as_ref()).await?;
        let clowder_id = substitute.get_clowder_id().await?;
        let betas: Vec<WalletBeta> = substitute
            .get_clowder_betas()
            .await?
            .into_iter()
            .filter(|beta| beta.clowder_id != clowder_id)
            .map(WalletBeta::from)
            .collect();

        if !exchanged_proofs.is_empty() {
            tracing::info!("Swapping exchanged proofs");
            let beta_provider = RandomBetaProvider::new(
                betas
                    .iter()
                    .map(|beta| (self.client_factory)(beta.url.clone()))
                    .collect(),
                clowder_id,
            )?;
            let pocket = self
                .pockets
                .default_slot()
                .pocket
                .with_beta_provider(Arc::new(beta_provider));
            let swap_config = SwapConfig {
                expiry: self.swap_expiry,
                alpha_pk: clowder_id,
                transaction: None,
            };
            self.swap_exchanged(
                pocket.as_ref(),
                substitute.clone(),
                &keysets_info,
                exchanged_proofs,
                swap_config,
            )
            .await
            .map_err(|_| Error::MigrationIncomplete(exchanged_ys.len()))?;
            self.mark_swapped_in(
                self.pockets.default_unit(),
                exchanged_ys,
                MigrationJournalState::Swapped,
            )
            .await?;
        }

        Ok(WalletConfig {
            mint: substitute.mint_url().to_owned(),
            mint_keyset_infos: keysets_info,
            clowder_id,
            betas,
            ..self.config()?
        })
    }

    async fn rebuild(&self, cfg: WalletConfig) -> Result<Arc<RwLock<Self>>> {
        let betas: Vec<(WalletBeta, Arc<dyn ClowderMintConnector>)> = cfg
            .betas
            .into_iter()
            .map(|beta| {
                let client = (self.client_factory)(beta.url.clone());
                (beta, client)
            })
            .collect();
        let beta_provider = RandomBetaProvider::new(
            betas.iter().map(|(_, client)| client.clone()).collect(),
            cfg.clowder_id,
        )?;

        let pockets = self.pockets.rebuild_with_beta_provider(
            self.pockets.units().cloned(),
            Arc::new(beta_provider),
            self.pocket_factory.as_ref(),
        )?;

        let wallet = Self::new(
            cfg.network,
            (self.client_factory)(cfg.mint),
            cfg.mint_keyset_infos,
            self.tx_repo.clone(),
            self.contact_repo.clone(),
            self.payment_request_repo.clone(),
            pockets,
            self.pocket_factory.clone(),
            cfg.name,
            cfg.wallet_id,
            cfg.pub_key,
            cfg.clowder_id,
            betas,
            self.client_factory.clone(),
            self.swap_expiry,
            self.nostr_transport.clone(),
            self.nostr_event_channel.clone(),
            self.nostr_repo.clone(),
            self.nostr_consumer.clone(),
            self.events.clone(),
        )
        .await;
        {
            let mut rebuilt = wallet.write().await;
            rebuilt.nostr_consumer_running = self.nostr_consumer_running.clone();
            rebuilt.nostr_shutdown = self.nostr_shutdown.clone();
            rebuilt.payment_request_paid = self.payment_request_paid.clone();
        }
        Ok(wallet)
    }

    async fn finish_migration(&self) -> Result<()> {
        let mut unfinished = 0;
        for (_, slot) in self.pockets.iter() {
            unfinished += slot
                .journal
                .load()
                .await?
                .values()
                .filter(|e| {
                    &e.header.substitute_url != self.client.mint_url()
                        && matches!(
                            e.state,
                            MigrationJournalState::Pending | MigrationJournalState::Exchanged(_)
                        )
                })
                .count();
        }

        if unfinished > 0 {
            return Err(Error::MigrationIncomplete(unfinished));
        }

        self.recover_held().await?;
        for (_, slot) in self.pockets.iter() {
            slot.journal.prune_swapped().await?;
        }

        Ok(())
    }

    async fn has_migration_entries(&self) -> Result<bool> {
        for (_, slot) in self.pockets.iter() {
            if slot
                .journal
                .load()
                .await?
                .values()
                .any(|e| &e.header.substitute_url == self.client.mint_url())
            {
                return Ok(true);
            }
        }

        Ok(false)
    }

    async fn prepare_pay_by_token(
        &self,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
    ) -> Result<PaymentSummary> {
        self.pockets.get(&unit)?;
        let infos = self.get_wallet_mint_keyset_infos().await?;

        let s_summary = self
            .pockets
            .default_slot()
            .pocket
            .prepare_send(amount, &infos)
            .await?;
        let summary = PaymentSummary::from(s_summary);
        let pref = PayReference {
            request_id: summary.request_id,
            unit: summary.unit.clone(),
            fees: summary.fees,
            ptype: WalletPaymentType::Token,
            memo: description,
        };
        self.current_payments.insert(pref.request_id, pref);
        Ok(summary)
    }

    async fn prepare_pay_to_contact(
        &self,
        contact_id: Uuid,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
    ) -> Result<PaymentSummary> {
        self.pockets.get(&unit)?;

        let Some(contact) = self.contact_repo.get_contact(contact_id).await? else {
            return Err(Error::ContactNotFound(contact_id.to_string()));
        };
        let Some(node_id) = contact.node_id else {
            return Err(Error::ContactMustHaveNodeId(contact.id.to_string()));
        };
        self.refresh_contact_relays(&contact.id).await;
        self.prepare_pay_node_id(node_id, amount, None, description)
            .await
    }

    async fn prepare_pay_to_node_id(
        &self,
        node_id: NodeId,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
    ) -> Result<PaymentSummary> {
        self.pockets.get(&unit)?;
        if node_id.network() != self.network() {
            return Err(Error::InvalidNetwork(self.network(), node_id.network()));
        }
        self.prepare_pay_node_id(node_id, amount, None, description)
            .await
    }

    // * Check if our alpha is offline
    // * If it is, determine the substitute
    // * Get proofs for the given amount (including the swap proof), mark them as pendingspent
    // * Do an offline-exchange from our alpha to the substitute (for all the fetched proofs)
    // * Swap the substitute proofs against the substitute beta, to the target amount
    //   * Change is persisted as foreign mint proofs and attempted to be reclaimed regularly
    // * Create Token from swapped target proofs and return Token
    async fn offline_pay_by_token(
        &self,
        request_id: Uuid,
        unit: CurrencyUnit,
        fees: TransactionFees,
        memo: Option<String>,
        now: u64,
    ) -> Result<(Uuid, Option<Token>)> {
        tracing::warn!(
            "Pay by Token: Wallet mint is offline - find substitute and attempt offline exchange for tokens"
        );
        self.pockets.get(&unit)?;
        if let Some(substitute) = self.mint_substitute().await? {
            tracing::info!("Substitute found: {}", substitute.mint);
            // Create substitute client
            let substitute_client = self.substitute_client(substitute.node_id, &substitute.mint)?;
            let substitute_clowder_id = substitute_client.get_clowder_id().await?;
            let evidence_digest = substitute_client
                .get_alpha_offline(self.clowder_id)
                .await?
                .evidence_digest
                .ok_or_else(|| Error::Swap("alpha not offline at substitute".into()))?;

            // Create beta provider for substitute to do attestation
            let beta_clients = substitute_client
                .as_ref()
                .get_clowder_betas()
                .await?
                .into_iter()
                .filter(|beta| beta.clowder_id != substitute_clowder_id)
                .map(|beta| (self.client_factory)(beta.url))
                .collect();

            let beta_provider = RandomBetaProvider::new(beta_clients, substitute_clowder_id)?;

            // Get keyset infos from substitute
            // Get local proofs
            tracing::debug!("Offline Pay by Token: Get Local Proofs");
            let (send_amount, local_proofs, _reservation) = self
                .pockets
                .default_slot()
                .pocket
                .return_proofs_to_send_for_offline_payment(request_id)
                .await?;
            // TODO: just for demo - remove afterwards
            tracing::warn!(
                "Offline Pay by Token - Local Token: {}",
                Token::BitcrV5(
                    BitcrTokenV5::new(
                        self.clowder_node_id(),
                        self.unit(),
                        local_proofs
                            .values()
                            .cloned()
                            .map(ecash::Proof::try_from)
                            .collect::<ecash::Result<_>>()?
                    )
                    .with_mint_url(to_mint_url(self.client.mint_url()).to_string())
                )
            );
            tracing::debug!("Offline Pay by Token: Offline Exchange");
            // Do offline exchange
            let substitute_proofs = self
                .offline_exchange(
                    substitute_client.as_ref(),
                    local_proofs.into_values().collect(),
                    substitute_clowder_id,
                    self.clowder_id,
                    evidence_digest,
                )
                .await?;

            // Fetch keyset infos
            let keysets_info = util::keyset_infos(substitute_client.as_ref()).await?;

            let kids: HashSet<ecash::Id> = substitute_proofs
                .iter()
                .map(|p| p.keyset_id.into())
                .collect();
            let mut keysets: HashMap<ecash::Id, KeySet> = HashMap::new();
            for kid in kids.iter() {
                let keyset = substitute_client.get_mint_keyset(*kid).await?;
                keysets.insert(*kid, keyset);
            }
            tracing::debug!("Offline Pay by Token: Swap to unlocked substitute proofs to target.");
            // create swap config for substitute
            let swap_config = SwapConfig {
                expiry: self.swap_expiry,
                alpha_pk: substitute_clowder_id,
                transaction: None,
            };
            // Swap to unlocked substitute proofs to target
            let unlocked_sending_proofs = self
                .pockets
                .default_slot()
                .pocket
                .swap_to_unlocked_substitute_proofs(
                    substitute_proofs,
                    &keysets_info,
                    keysets,
                    substitute_client.clone(),
                    substitute_clowder_id,
                    beta_provider,
                    send_amount,
                    swap_config,
                )
                .await?;

            // Create Token
            let (ys, proofs): (Vec<cashu::PublicKey>, Vec<cashu::Proof>) = unlocked_sending_proofs
                .into_iter()
                .map(|proof| (proof.y().expect("Hash to curve should not fail"), proof))
                .unzip();
            tracing::debug!("Offline Pay by Token: Create Token");
            let substitute_clowder_node_id = NodeId::new(substitute_clowder_id, self.network());
            let amount = proofs.total_amount()?;
            let mut token = BitcrTokenV5::new(
                substitute_clowder_node_id,
                self.unit(),
                proofs
                    .into_iter()
                    .map(ecash::Proof::try_from)
                    .collect::<ecash::Result<_>>()?,
            )
            .with_mint_url(to_mint_url(&substitute.mint).to_string());
            if let Some(ref m) = memo {
                token = token.with_memo(m.to_string());
            }

            // Create Transaction
            let partial_tx = Transaction {
                id: Uuid::new_v4(),
                mint_url: to_mint_url(&substitute.mint),
                fees,
                direction: TransactionDirection::Outgoing,
                memo,
                tstamp: now,
                unit: unit.clone(),
                ys,
                status: TransactionStatus::Pending,
                payment_type: PaymentType::Token,
                amount,
                quote_id: None,
                payment_request_id: None,
                nostr_event_id: None,
                btc_tx_id: None,
                contact_node_id: None,
                linked_txs: vec![],
            };
            let tx_id = self.store_tx(partial_tx).await?;
            Ok((tx_id, Some(Token::BitcrV5(token))))
        } else {
            Err(Error::NoSubstitute)
        }
    }

    async fn is_nostr_connected(&self) -> bool {
        self.nostr_transport.has_connected_relays().await
            && *self.nostr_consumer_running.lock().await
    }

    async fn start_nostr_listener(&self, handed_over: Option<NostrReceiver>) {
        let nostr_receiver = match handed_over {
            Some(nostr_receiver) => nostr_receiver,
            None => {
                // subscribe before events are published to avoid events being lost
                let nostr_receiver = self.nostr_event_channel.subscribe();
                self.nostr_connect(self.nostr_consumer()).await;
                nostr_receiver
            }
        };
        self.listen_nostr(nostr_receiver);
    }

    fn take_nostr_listener(&self) -> Option<NostrListener> {
        self.nostr_listener.lock().unwrap().take()
    }

    async fn fetch_nostr_relays(
        &self,
        npub: nostr::key::PublicKey,
        relays: Vec<RelayUrl>,
    ) -> Vec<RelayUrl> {
        match self
            .nostr_transport
            .fetch_relay_list(npub, relays.clone())
            .await
        {
            Ok(fetched) if !fetched.is_empty() => fetched,
            Ok(_) => relays,
            Err(e) => {
                tracing::warn!("Could not fetch relays for {npub}, using known relays: {e}");
                relays
            }
        }
    }

    fn rename(&mut self, new_name: String) {
        self.name = new_name;
    }

    async fn delete(&self) -> Result<()> {
        // shut down nostr client
        self.nostr_transport.shutdown().await;
        // shut down nostr consumer
        self.nostr_shutdown.cancel();
        // Delete all open pockets
        for (unit, slot) in self.pockets.iter() {
            if let Err(e) = slot.pocket.delete().await {
                tracing::error!("Error deleting pocket {unit} for wallet {}: {e}", self.id());
            }
        }

        // delete transaction tables
        if let Err(e) = self.tx_repo.delete_repo().await {
            tracing::error!(
                "Error deleting transaction DB for wallet {}: {e}",
                self.id()
            )
        }

        // delete nostr tables
        if let Err(e) = self.nostr_repo.delete_repo().await {
            tracing::error!("Error deleting nostr DB for wallet {}: {e}", self.id())
        }

        // delete contact tables
        if let Err(e) = self.contact_repo.delete_repo().await {
            tracing::error!("Error deleting contact DB for wallet {}: {e}", self.id())
        }

        // delete pending payment request tables
        if let Err(e) = self.payment_request_repo.delete_repo().await {
            tracing::error!(
                "Error deleting pending payment request DB for wallet {}: {e}",
                self.id()
            )
        }

        Ok(())
    }

    async fn create_shareable_remote_payment_request(
        &self,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
    ) -> Result<(Uuid, String)> {
        let payload = ContactPaymentRequestPayload::new(
            self.node_id(),
            amount,
            unit.clone(),
            description.clone(),
            None,
            to_mint_url(self.client.mint_url()),
        );
        let payment_req_id = payload.id;
        let created_at = payload.created_at;
        let event: EventEnvelope =
            bcr_wallet_core::event::Event::new_contact_payment_request(payload).try_into()?;
        let encoded_payload = base58::encode(&borsh::to_vec(&event)?);

        let outgoing_payment_request = PaymentRequest {
            id: payment_req_id,
            node_id: None,
            amount,
            unit,
            description,
            deadline: None,
            created_at,
            state: PaymentRequestState::Pending,
            direction: PaymentRequestDirection::Outgoing,
            history: Vec::new(),
            tombstone: false,
        };
        self.store_payment_request(outgoing_payment_request).await?;

        Ok((payment_req_id, encoded_payload))
    }

    async fn prepare_pay_shared_payment_request(
        &self,
        payment_req: String,
    ) -> Result<PaymentSummary> {
        if let Ok(decoded_event) = base58::decode(&payment_req)
            && let Ok(deserialized_event) = borsh::from_slice::<EventEnvelope>(&decoded_event)
        {
            match deserialized_event.event_type {
                bcr_wallet_core::event::EventType::ContactPaymentRequest => {
                    if let Ok(deserialized_payload) =
                        borsh::from_slice::<ContactPaymentRequestPayload>(&deserialized_event.data)
                    {
                        self.pockets.get(&deserialized_payload.unit)?;
                        if deserialized_payload.sender.network() != self.network() {
                            return Err(Error::InvalidNetwork(
                                self.network(),
                                deserialized_payload.sender.network(),
                            ));
                        }
                        self.prepare_pay_node_id(
                            deserialized_payload.sender,
                            deserialized_payload.amount,
                            Some(deserialized_payload.id),
                            deserialized_payload.memo,
                        )
                        .await
                    } else {
                        Err(Error::UnknownPaymentRequest(payment_req))
                    }
                }
                _ => Err(Error::UnknownPaymentRequest(payment_req)),
            }
        } else {
            Err(Error::UnknownPaymentRequest(payment_req))
        }
    }

    async fn request_payment_from_contact(
        &self,
        contact_id: Uuid,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
        deadline: Option<u64>,
    ) -> Result<Uuid> {
        self.refresh_contact_relays(&contact_id).await;
        let Ok(Some(contact)) = self.contact_repo.get_contact(contact_id).await else {
            return Err(Error::ContactNotFound(contact_id.to_string()));
        };
        let Some(node_id) = contact.node_id else {
            return Err(Error::ContactMustHaveNodeId(contact.id.to_string()));
        };
        self.send_payment_request(
            node_id,
            contact.nostr_relays,
            amount,
            unit,
            description,
            deadline,
        )
        .await
    }

    async fn request_payment_from_node_id(
        &self,
        node_id: NodeId,
        amount: Amount,
        unit: CurrencyUnit,
        description: Option<String>,
        deadline: Option<u64>,
    ) -> Result<Uuid> {
        if node_id.network() != self.network() {
            return Err(Error::InvalidNetwork(self.network(), node_id.network()));
        }
        let relays = self
            .fetch_nostr_relays(node_id.npub(), self.nostr_transport.relays().to_owned())
            .await;
        self.send_payment_request(node_id, relays, amount, unit, description, deadline)
            .await
    }

    fn nostr_event_channel(&self) -> NostrEventChannel {
        self.nostr_event_channel.clone()
    }

    async fn list_payment_requests(
        &self,
        direction: PaymentRequestDirection,
        states: Vec<PaymentRequestState>,
    ) -> Result<Vec<PaymentRequest>> {
        let res = self
            .payment_request_repo
            .list_payment_requests(direction, &states)
            .await?;
        Ok(res)
    }

    async fn get_payment_request(&self, payment_req_id: Uuid) -> Result<Option<PaymentRequest>> {
        let res = self
            .payment_request_repo
            .get_payment_request(payment_req_id)
            .await?;
        Ok(res)
    }

    async fn add_payment_request(
        &self,
        pending_incoming_payment_request: PaymentRequest,
    ) -> Result<()> {
        self.store_payment_request(pending_incoming_payment_request)
            .await
    }

    async fn prepare_pay_payment_request(&self, payment_req_id: Uuid) -> Result<PaymentSummary> {
        let Some(req) = self
            .payment_request_repo
            .get_payment_request(payment_req_id)
            .await?
        else {
            return Err(Error::PaymentRequestNotFound(payment_req_id));
        };
        // can only pay incoming payment requests
        if req.direction == PaymentRequestDirection::Outgoing {
            return Err(Error::PaymentRequestInWrongState(payment_req_id));
        }
        // can only pay pending payment requests
        if req.state != PaymentRequestState::Pending {
            return Err(Error::PaymentRequestInWrongState(payment_req_id));
        }
        let Some(node_id) = req.node_id else {
            return Err(Error::PaymentRequestInWrongState(payment_req_id));
        };
        self.pockets.get(&req.unit)?;
        self.prepare_pay_node_id(node_id, req.amount, Some(req.id), req.description)
            .await
    }

    async fn reject_payment_request(&self, payment_req_id: Uuid) -> Result<()> {
        self.resolve_payment_request(payment_req_id, PaymentRequestActionKind::Reject)
            .await
    }

    async fn cancel_payment_request(&self, payment_req_id: Uuid) -> Result<()> {
        self.resolve_payment_request(payment_req_id, PaymentRequestActionKind::Cancel)
            .await
    }

    async fn mark_payment_request_as_paid(
        &self,
        payment_req_id: Uuid,
        tx_id: Uuid,
        payer: NodeId,
        origin: PaymentRequestActionOrigin,
    ) -> Result<()> {
        // paid overrides rejected/cancelled, if it's set
        let outcome = self
            .payment_request_repo
            .apply_payment_request_transition(
                payment_req_id,
                PaymentRequestTransition {
                    target_state: PaymentRequestState::Paid { tx_id },
                    actor: Some(payer),
                    at: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                    origin,
                    reason: None,
                },
            )
            .await
            .map_err(|e| match e {
                bcr_wallet_persistence::error::Error::PaymentRequestNotFound(_) => {
                    Error::PaymentRequestNotFound(payment_req_id)
                }
                other => other.into(),
            })?;
        match outcome {
            PaymentRequestTransitionOutcome::Applied => {
                self.payment_request_paid.notify_waiters();
                self.emit(WalletEventKind::PaymentRequestUpdated(payment_req_id));
                Ok(())
            }
            PaymentRequestTransitionOutcome::AlreadyApplied => Ok(()),
            PaymentRequestTransitionOutcome::Conflicted => {
                Err(Error::PaymentRequestInWrongState(payment_req_id))
            }
        }
    }
}

/// The proofs of an on-chain melt cover amount + network_fee + melt_fee; returns the amount.
fn onchain_sent_amount(
    proofs_total: cashu::Amount,
    fees: &TransactionFees,
) -> Result<cashu::Amount> {
    proofs_total
        .checked_sub(fees.network)
        .and_then(|a| a.checked_sub(fees.melt))
        .ok_or_else(|| {
            Error::MintingError(format!(
                "melt proofs total {proofs_total} is less than fees {} and {}",
                fees.network, fees.melt
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fees(network: u64, melt: u64) -> TransactionFees {
        TransactionFees {
            swap: cashu::Amount::ZERO,
            network: cashu::Amount::from(network),
            melt: cashu::Amount::from(melt),
        }
    }

    #[test]
    fn checked_payment_target_melt_sent_amount() {
        let total = cashu::Amount::from(10);
        assert!(onchain_sent_amount(total, &fees(6, 5)).is_err());
        assert!(onchain_sent_amount(total, &fees(11, 0)).is_err());
        assert_eq!(
            onchain_sent_amount(total, &fees(6, 4)).unwrap(),
            cashu::Amount::ZERO
        );
        assert_eq!(
            onchain_sent_amount(total, &fees(3, 2)).unwrap(),
            cashu::Amount::from(5)
        );
    }
}
