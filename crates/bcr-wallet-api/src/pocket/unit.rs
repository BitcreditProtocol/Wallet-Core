use crate::{
    ClowderMintConnector,
    error::{Error, Result},
    external::mint::ClientFactory,
    pocket::*,
    wallet::types::SwapConfig,
};
use async_trait::async_trait;
use bcr_common::{
    cashu::{
        self, Amount, CurrencyUnit, Proof, ProofsMethods, amount::SplitTarget, nut00 as cdk00,
        nut01 as cdk01,
    },
    core::{
        htlc,
        maturity::is_matured,
        mint::{issued, quote_id},
        swap::wallet::{PaymentPlan, prepare_melt, prepare_payment},
    },
    ecash::{self, KeySet, KeySetInfo},
    wire::{
        common::{self as wire_common, ProtestOutcome},
        melt as wire_melt, mint as wire_mint,
    },
};
use bcr_wallet_core::types::{
    ForeignMintProof, ForeignMintProofReason, MeltSummary, MintQuote, MintSummary, Seed,
    SendSummary, Transaction, TransactionFees,
};
use bcr_wallet_persistence::{
    ExchangeRecord, MeltCommitmentRecord, MintMeltRepository, PocketRepository,
    SwapCommitmentRecord,
};
use bitcoin::{hashes::sha256::Hash as Sha256, secp256k1};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};
use uuid::Uuid;

#[async_trait]
pub trait UnitPocketApi: super::PocketApi {
    /// Reclaim the proofs for the given ys
    /// returns the amount reclaimed
    async fn reclaim_proofs(
        &self,
        ys: &[cashu::PublicKey],
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
        swap_config: SwapConfig,
    ) -> Result<Amount>;
    /// Attempt to recover proofs, which are pending, but not part of
    /// a pending transaction
    async fn recover_pending_stale_proofs(
        &self,
        pending_txs_ys: &[cashu::PublicKey],
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
        swap_config: SwapConfig,
    ) -> Result<Amount>;
    /// Checks and cleans up spent proofs
    async fn clean_up_spent_proofs(&self, client: Arc<dyn ClowderMintConnector>) -> Result<usize>;
    async fn fetch_foreign_mint_proofs(&self) -> Result<Vec<ForeignMintProof>>;
    async fn delete_foreign_mint_proofs(
        &self,
        clowder_id: secp256k1::PublicKey,
        ys: Vec<cdk01::PublicKey>,
    );
    async fn prepare_onchain_melt(
        &self,
        address: String,
        amount: u64,
        network_fee: u64,
        melt_fee: u64,
        credit_fee_ppk: u64,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
        swap_config: SwapConfig,
    ) -> Result<MeltSummary>;
    async fn pay_onchain_melt(
        &self,
        rid: Uuid,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<(
        bitcoin::Txid,
        Uuid,
        HashMap<cashu::PublicKey, cashu::Proof>,
        super::Reservation,
    )>;
    async fn mint_onchain(
        &self,
        amount: bitcoin::Amount,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<MintSummary>;
    async fn check_pending_mints(
        &self,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<BTreeMap<Uuid, CheckPendingMintResult>>;
    async fn reclaim_mint(
        &self,
        qid: Uuid,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<CheckPendingMintResult>;
    async fn finish_reclaims(
        &self,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<Vec<(Uuid, CheckPendingMintResult)>>;
    async fn mint_quotes(&self) -> Result<Vec<MintQuote>>;
    async fn protest_mint(
        &self,
        qid: Uuid,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<ProtestResult>;
    async fn check_pending_commitments(
        &self,
        tstamp: u64,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<Vec<(Transaction, bitcoin::secp256k1::schnorr::Signature)>>;
    async fn has_commitment(
        &self,
        commitment_sig: bitcoin::secp256k1::schnorr::Signature,
    ) -> Result<bool>;
    async fn protest_swap(
        &self,
        commitment_sig: bitcoin::secp256k1::schnorr::Signature,
        alpha_client: Arc<dyn ClowderMintConnector>,
    ) -> Result<ProtestResult>;
    async fn protest_melt(&self, quote_id: Uuid) -> Result<MeltProtestResult>;
    async fn list_melt_commitments(&self) -> Result<Vec<(Uuid, u64)>>;
    /// Stores the exchange record, then HTLC-locks its alpha inputs, keeping the lock swap's
    /// commitment until the record holds the locked proofs.
    async fn lock_exchange(
        &self,
        record: ExchangeRecord,
        keysets: HashMap<ecash::Id, KeySet>,
        alpha_client: Arc<dyn ClowderMintConnector>,
        swap_config: SwapConfig,
        alpha_beta: Arc<dyn BetaProvider>,
    ) -> Result<Vec<Proof>>;
    async fn delete_exchange_record(&self, hash_lock: Sha256) -> Result<()>;
    async fn delete_swap_commitment(&self, commitment: bitcoin::secp256k1::schnorr::Signature);
    fn exchange_key(&self, proofs: &[Proof]) -> Result<cashu::SecretKey>;
    /// Refunds every exchange past its locktime as foreign mint proofs of its alpha.
    async fn refund_expired_exchanges(
        &self,
        tstamp: u64,
        client_factory: &ClientFactory,
    ) -> Result<usize>;
    fn with_beta_provider(&self, beta: Arc<dyn BetaProvider>) -> Box<dyn UnitPocketApi>;
}

#[derive(Debug, Clone)]
pub struct ProtestResult {
    pub status: wire_common::ProtestStatus,
    pub result: Option<(cashu::Amount, Vec<cashu::PublicKey>)>,
}

#[derive(Debug, Clone)]
pub struct MeltProtestResult {
    pub base: ProtestResult,
    pub fees: TransactionFees,
    pub txid: Option<bitcoin::Txid>,
}

#[derive(Debug, Clone)]
pub struct CheckPendingMintResult {
    pub amount: cashu::Amount,
    pub fee: cashu::Amount,
    pub ys: Vec<cashu::PublicKey>,
}

/// The smallest fee that pays `credit_fee` on the credit covering `base` and the fee itself,
/// once `debit` is used up.
fn credit_fee_on_top(base: u64, debit: u64, ppk: u64) -> Result<u64> {
    let credit = u128::from(base.saturating_sub(debit));
    if credit == 0 || ppk == 0 {
        return Ok(0);
    }
    if ppk >= 1000 {
        return Err(Error::MintingError(format!(
            "credit exchange fee of {ppk} ppk leaves nothing to melt"
        )));
    }
    u64::try_from((credit * u128::from(ppk)).div_ceil(u128::from(1000 - ppk)))
        .map_err(|_| Error::MintingError(String::from("credit fee overflows")))
}

struct MeltReference {
    rid: Uuid,
    commitment: MeltCommitmentRecord,
    reservation: super::Reservation,
}

///////////////////////////////////////////// unit pocket
pub struct Pocket {
    pub unit: cashu::CurrencyUnit,
    pub pdb: Arc<dyn PocketRepository>,
    pub mdb: Arc<dyn MintMeltRepository>,
    seed: Seed,
    beta: Arc<dyn super::BetaProvider>,

    prepared_sends: super::Prepared<SendReference>,
    prepared_melts: super::Prepared<MeltReference>,
    reclaiming: tokio::sync::Mutex<()>,
    in_flight: InFlight,
}

/// The stored commitment of the lock swap spending `record`'s alpha inputs, if any
fn lock_swap_commitment(
    record: &ExchangeRecord,
    commitments: &[SwapCommitmentRecord],
) -> Option<SwapCommitmentRecord> {
    let blinds: HashSet<cdk01::PublicKey> = record
        .blinded_messages()
        .into_iter()
        .map(|blind| blind.blinded_secret)
        .collect();
    commitments
        .iter()
        .find(|c| {
            c.outputs.len() == blinds.len()
                && c.outputs.iter().all(|o| blinds.contains(&o.blinded_secret))
        })
        .cloned()
}

/// Signs `proofs` for the HTLC refund path with `record`'s refund key. No preimage: a valid
/// one makes the mint check the receiver path instead (NUT-14).
fn refund_proofs(record: &ExchangeRecord, mut proofs: Vec<Proof>) -> Result<Vec<Proof>> {
    let refund_key = cashu::SecretKey::from(record.refund_secret);
    for proof in proofs.iter_mut() {
        htlc::sign_htlc(proof, "", &refund_key)?;
    }
    Ok(proofs)
}

impl Pocket {
    pub fn new(
        unit: CurrencyUnit,
        pdb: Arc<dyn PocketRepository>,
        mdb: Arc<dyn MintMeltRepository>,
        seed: Seed,
        beta: Arc<dyn super::BetaProvider>,
    ) -> Self {
        Self {
            unit,
            pdb,
            mdb,
            seed,
            beta,
            prepared_sends: Default::default(),
            prepared_melts: Default::default(),
            reclaiming: Default::default(),
            in_flight: InFlight::default(),
        }
    }

    /// Whether `info` is a keyset of this pocket's unit. Wallets hand pockets the keysets of
    /// every unit their mint offers, so each pocket keeps to its own.
    fn holds(&self, info: &KeySetInfo) -> bool {
        cashu::CurrencyUnit::from(info.unit) == self.unit
    }

    /// Stores the proofs refunding `record` as foreign mint proofs of its alpha, then deletes
    /// it. Returns false, keeping it, while its unanswered lock swap's outcome is unknown.
    async fn refund_exchange(
        &self,
        record: ExchangeRecord,
        commitments: &[SwapCommitmentRecord],
        tstamp: u64,
        client_factory: &ClientFactory,
    ) -> Result<bool> {
        let commitment = lock_swap_commitment(&record, commitments);
        let proofs = match (record.locked_proofs.clone(), &commitment) {
            (Some(locked), _) => refund_proofs(&record, locked)?,
            (None, None) => record.alpha_inputs.clone(),
            (None, Some(commitment)) if commitment.expiry >= tstamp => return Ok(false),
            (None, Some(commitment)) => {
                match Self::recover_lock_swap(&record, commitment, client_factory).await? {
                    Some(proofs) => proofs,
                    None => return Ok(false),
                }
            }
        };
        for proof in proofs {
            self.pdb
                .store_foreign_mint_proof(ForeignMintProof {
                    clowder_id: record.alpha_clowder_id,
                    proof,
                    reason: ForeignMintProofReason::ExchangeRefund {
                        alpha_url: record.alpha_url.clone(),
                    },
                })
                .await?;
        }
        self.pdb.delete_exchange_record(record.hash_lock).await?;
        if let Some(commitment) = commitment {
            self.pdb.delete_commitment(commitment.commitment).await?;
        }
        Ok(true)
    }

    /// The proofs refunding `record` after its unanswered lock swap expired: its alpha inputs
    /// if the swap never executed, else the locked outputs restored from the alpha or won by
    /// protest. None while the protest is unresolved.
    async fn recover_lock_swap(
        record: &ExchangeRecord,
        commitment: &SwapCommitmentRecord,
        client_factory: &ClientFactory,
    ) -> Result<Option<Vec<Proof>>> {
        let alpha_client = client_factory(record.alpha_url.clone());
        let blinds = record.blinded_messages();
        let restored = alpha_client
            .post_restore(cashu::RestoreRequest {
                outputs: blinds.clone(),
            })
            .await?;
        let mut restored: HashMap<cdk01::PublicKey, cdk00::BlindSignature> = restored
            .into_iter()
            .map(|(blind, signature)| (blind.blinded_secret, signature))
            .collect();
        let signatures = match blinds
            .iter()
            .map(|blind| restored.remove(&blind.blinded_secret))
            .collect::<Option<Vec<_>>>()
        {
            Some(signatures) => signatures,
            None => {
                let states = alpha_client
                    .post_check_state(cashu::CheckStateRequest {
                        ys: commitment.inputs.clone(),
                    })
                    .await?;
                if states.len() == commitment.inputs.len()
                    && states.iter().all(|s| s.state == cashu::State::Unspent)
                {
                    return Ok(Some(record.alpha_inputs.clone()));
                }
                let betas = alpha_client
                    .get_clowder_betas()
                    .await?
                    .into_iter()
                    .filter(|beta| beta.clowder_id != record.alpha_clowder_id)
                    .map(|beta| client_factory(beta.url))
                    .collect();
                let alpha_beta = super::RandomBetaProvider::new(betas, record.alpha_clowder_id)?;
                let inputs =
                    crate::wallet::util::remove_dleq_from_proofs(record.alpha_inputs.clone());
                let response = super::post_swap_protest(
                    commitment,
                    inputs,
                    &record.premints,
                    alpha_client.as_ref(),
                    &alpha_beta,
                )
                .await?;
                match response {
                    ProtestOutcome::Resolved(locked) => {
                        return Ok(Some(refund_proofs(record, locked)?));
                    }
                    outcome => {
                        let (status, _) = outcome.into_parts();
                        tracing::warn!(
                            "Protest of lock swap {} for exchange {} returned {status:?}, retrying next run",
                            commitment.commitment,
                            record.hash_lock
                        );
                        return Ok(None);
                    }
                }
            }
        };

        let keysets =
            super::fetch_keysets(alpha_client.as_ref(), record.premints.keys().copied()).await?;
        let locked = super::unblind_by_keyset(&record.premints, signatures, &keysets)?;
        Ok(Some(refund_proofs(record, locked)?))
    }

    fn validate_keysets<'a>(
        &self,
        keysets_info: &'a HashMap<ecash::Id, KeySetInfo>,
        inputs: &[cdk00::Proof],
    ) -> Result<HashMap<ecash::Id, &'a KeySetInfo>> {
        let infos = collect_keyset_infos_from_proofs(inputs.iter(), keysets_info)?;
        for info in infos.values() {
            if !self.holds(info) {
                return Err(Error::InvalidCurrencyUnit(info.unit.clone().to_string()));
            }
            if !info.active {
                return Err(Error::InactiveKeyset(info.id));
            }
        }
        Ok(infos)
    }

    async fn committed_proofs(
        &self,
        record: &bcr_wallet_persistence::SwapCommitmentRecord,
    ) -> Vec<cdk00::Proof> {
        if !record.input_proofs.is_empty() {
            return record.input_proofs.clone();
        }
        match self.pdb.load_proofs(&record.inputs).await {
            Ok(proofs) => proofs.into_values().collect(),
            Err(e) => {
                tracing::warn!("Commitment {} inputs not found: {e}", record.commitment);
                Vec::new()
            }
        }
    }

    /// Sets the inputs of a request the alpha refused back to Unspent, so migrating away from
    /// the rabid alpha carries them. Inputs that are no longer PendingSpent are left alone.
    async fn release_refused_inputs(&self, ys: &[cdk01::PublicKey]) {
        for y in ys {
            match self.pdb.load_proof(*y).await {
                Ok((_, cdk07::State::PendingSpent)) => {
                    if let Err(e) = self.pdb.revert_pendingspent_to_unspent(*y).await {
                        tracing::error!("failed to release refused input {y}: {e}");
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::debug!("refused input {y} not in the pocket: {e}"),
            }
        }
    }

    async fn recover_commitment(
        &self,
        mut record: bcr_wallet_persistence::SwapCommitmentRecord,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<Option<Transaction>> {
        let commitment = record.commitment;
        let receive = record.transaction.take();
        let ys = record.inputs.clone();
        let committed = sum_amounts(record.outputs.iter().map(|output| output.amount))?;
        let proofs = self.committed_proofs(&record).await;
        let protestable = !proofs.is_empty();
        if let Some((signatures, premints)) =
            super::resume_commitment(client.as_ref(), record, proofs).await?
        {
            let keysets = super::fetch_keysets(client.as_ref(), premints.keys().copied()).await?;
            for proof in super::unblind_by_keyset(&premints, signatures, &keysets)? {
                self.pdb.store_new(proof).await?;
            }
        } else if !protestable {
            tracing::warn!(
                "Swap commitment {commitment} has no input proofs to protest and restored nothing - deleting record."
            );
            self.pdb.delete_commitment(commitment).await?;
            return Ok(None);
        } else {
            match self.protest_committed(commitment, client).await?.status {
                wire_common::ProtestStatus::Resolved => {}
                wire_common::ProtestStatus::Rabid => {
                    self.pdb.delete_commitment(commitment).await?;
                    return Ok(None);
                }
                wire_common::ProtestStatus::Offline => {
                    return Err(Error::MintClientServiceUnavailable(format!(
                        "swap protest for {commitment} is offline"
                    )));
                }
            }
        }
        if receive.is_none() {
            self.pdb.delete_commitment(commitment).await?;
        }
        Ok(receive.map(|tx| super::received(tx, ys, committed)))
    }

    async fn protest_committed(
        &self,
        commitment_sig: bitcoin::secp256k1::schnorr::Signature,
        alpha_client: Arc<dyn ClowderMintConnector>,
    ) -> Result<ProtestResult> {
        let record = self.pdb.load_commitment(commitment_sig).await?;
        let proofs = self.committed_proofs(&record).await;
        let response = super::post_swap_protest(
            &record,
            proofs,
            &record.premints,
            alpha_client.as_ref(),
            self.beta.as_ref(),
        )
        .await?;

        match response {
            ProtestOutcome::Resolved(unblinded) => {
                let (amount, ys) = self.store_minted_proofs(unblinded).await?;

                tracing::info!("Swap protest resolved for {commitment_sig}, received {amount}");
                Ok(ProtestResult {
                    status: wire_common::ProtestStatus::Resolved,
                    result: Some((amount, ys)),
                })
            }
            ProtestOutcome::Rabid => {
                tracing::warn!("Swap protest for {commitment_sig} returned rabid");
                self.release_refused_inputs(&record.inputs).await;
                Ok(ProtestResult {
                    status: wire_common::ProtestStatus::Rabid,
                    result: None,
                })
            }
            ProtestOutcome::Offline => {
                tracing::warn!("Swap protest for {commitment_sig} returned offline");
                Ok(ProtestResult {
                    status: wire_common::ProtestStatus::Offline,
                    result: None,
                })
            }
        }
    }

    async fn digest_proofs(
        &self,
        client: Arc<dyn ClowderMintConnector>,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        inputs: HashMap<cdk01::PublicKey, cdk00::Proof>,
        swap_config: SwapConfig,
    ) -> Result<(Amount, Vec<cdk01::PublicKey>)> {
        let (cashed_in, ys, commitment) = self
            .digest_committed(client, keysets_info, inputs, swap_config)
            .await?;
        if let Some(commitment) = commitment {
            super::delete_swap_commitment(self.pdb.as_ref(), commitment).await;
        }
        Ok((cashed_in, ys))
    }

    async fn digest_committed(
        &self,
        client: Arc<dyn ClowderMintConnector>,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        inputs: HashMap<cdk01::PublicKey, cdk00::Proof>,
        swap_config: SwapConfig,
    ) -> Result<(
        Amount,
        Vec<cdk01::PublicKey>,
        Option<bitcoin::secp256k1::schnorr::Signature>,
    )> {
        let keysets_info: HashMap<cashu::Id, KeySetInfo> = keysets_info
            .iter()
            .map(|(id, info)| ((*id).into(), info.clone()))
            .collect();
        if inputs.is_empty() {
            tracing::warn!("DbPocket::digest_proofs: empty inputs");
            return Ok((Amount::ZERO, Vec::new(), None));
        }
        // prepare data
        let (ys, swap_proofs): (Vec<_>, Vec<_>) = inputs.into_iter().unzip();

        // create swap plan
        let swap_plan: BTreeMap<_, _> = prepare_swap(&swap_proofs, &keysets_info)?
            .into_iter()
            .collect();
        tracing::debug!("Digest proofs - swap plan: {swap_plan:?}");

        // collect keysets first as we don't want any failure once the swap request
        // has been made
        let keysets = super::fetch_keysets(
            client.as_ref(),
            swap_proofs.iter().map(|p| p.keyset_id.into()),
        )
        .await?;

        let attestation = self.beta.attest(&swap_proofs).await?;

        // prepare the premints
        let mut counters = Counters::for_inputs(self.pdb.as_ref(), &self.in_flight, &swap_proofs)?;
        let mut premints: BTreeMap<ecash::Id, cdk00::PreMintSecrets> = BTreeMap::new();
        for (kid, amount) in swap_plan {
            let kid: ecash::Id = kid.into();
            let premint = counters
                .premint_from_counter(&self.seed, kid, amount, &SplitTarget::None, &keysets[&kid])
                .await?;
            premints.insert(kid, premint);
        }

        // swap
        let (cashed_in, commitment) = swap(
            self.unit.clone(),
            swap_proofs,
            premints,
            &mut counters,
            keysets,
            client,
            self.pdb.as_ref(),
            swap_config,
            attestation,
        )
        .await?;
        Ok((cashed_in, ys, Some(commitment)))
    }

    async fn compute_send_costs(
        &self,
        target_amount: Amount,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    ) -> Result<(SendSummary, SendReference)> {
        self.compute_send_costs_from(target_amount, keysets_info, false)
            .await
    }

    async fn compute_send_costs_from(
        &self,
        target_amount: Amount,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        debit_first: bool,
    ) -> Result<(SendSummary, SendReference)> {
        let unspent_proofs = self.pdb.list_unspent().await?;
        let mut free_proofs = unspent_proofs.clone();
        for ys in self.prepared_sends.collect(|r| r.plan.inputs().to_vec()) {
            for y in ys {
                free_proofs.remove(&y);
            }
        }
        match self.plan_send(target_amount, &free_proofs, keysets_info, debit_first) {
            Err(Error::InsufficientBalance(..)) if free_proofs.len() < unspent_proofs.len() => {
                self.plan_send(target_amount, &unspent_proofs, keysets_info, debit_first)
            }
            planned => planned,
        }
    }

    fn plan_send(
        &self,
        target_amount: Amount,
        unspent_proofs: &HashMap<cdk01::PublicKey, Proof>,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        debit_first: bool,
    ) -> Result<(SendSummary, SendReference)> {
        let mut proofs: Vec<(&cdk01::PublicKey, &Proof)> = unspent_proofs.iter().collect();
        // sort by amount as required by `prepare_payment`, ties spend the earliest expiring keyset first
        proofs.sort_by_key(|(y, proof)| {
            let expiry = keysets_info
                .get(&proof.keyset_id.into())
                .and_then(|info| info.final_expiry);
            (
                proof.amount,
                expiry.unwrap_or(u64::MAX),
                proof.keyset_id,
                **y,
            )
        });
        let proofs: Vec<Proof> = proofs.into_iter().map(|(_, p)| p.clone()).collect();

        let infos = collect_keyset_infos_from_proofs(unspent_proofs.values(), keysets_info)?;
        let kinfos: HashMap<cashu::Id, KeySetInfo> = infos
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).clone()))
            .collect();

        let payment_plan = if debit_first {
            let now = time::OffsetDateTime::now_utc();
            prepare_melt(&proofs, &kinfos, target_amount, now)?
        } else {
            prepare_payment(&proofs, target_amount, &kinfos)?
        };
        let (pocket_summary, send_ref) = match payment_plan {
            PaymentPlan::Ready { inputs, .. } => {
                let mut pocket_summary = SendSummary::new();
                pocket_summary.amount = target_amount;
                pocket_summary.unit = self.unit.clone();

                let send_ref = SendReference {
                    target_amount,
                    plan: SendPlan::Ready {
                        proofs: inputs
                            .iter()
                            .map(|proof| proof.y())
                            .collect::<std::result::Result<Vec<cashu::PublicKey>, _>>()?,
                    },
                };
                (pocket_summary, send_ref)
            }
            PaymentPlan::NeedSwap {
                inputs,
                target,
                estimated_fee,
                ..
            } => {
                let mut pocket_summary = SendSummary::new();
                pocket_summary.amount = target_amount;
                pocket_summary.unit = self.unit.clone();
                pocket_summary.fees = TransactionFees {
                    swap: estimated_fee,
                    ..Default::default()
                };
                let SplitTarget::Value(target_amount) = target else {
                    return Err(Error::InvalidSplitTarget);
                };
                let send_ref = SendReference {
                    target_amount,
                    plan: SendPlan::NeedSwap {
                        inputs: inputs
                            .iter()
                            .map(|proof| proof.y())
                            .collect::<std::result::Result<Vec<cashu::PublicKey>, _>>()?,
                        target: target_amount,
                        estimated_fee,
                        debit_first,
                    },
                };
                (pocket_summary, send_ref)
            }
        };

        Ok((pocket_summary, send_ref))
    }

    /// Plans a melt that spends debit before credit, and returns the exchange fee on its credit.
    async fn compute_melt_costs(
        &self,
        base_amount: u64,
        credit_fee_ppk: u64,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    ) -> Result<(SendSummary, SendReference, u64)> {
        let overflow = || Error::MintingError(String::from("melt amount overflows"));
        let now = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        let debit_in = |amounts: &[(cashu::Id, Amount)]| {
            let debit = amounts.iter().filter(|(kid, _)| {
                let info = keysets_info.get(&(*kid).into());
                is_matured(info.and_then(|info| info.final_expiry), now)
            });
            sum_amounts(debit.map(|(_, amount)| *amount)).map(u64::from)
        };
        let mut target = base_amount;
        loop {
            let (mut summary, mut send_ref) = self
                .compute_send_costs_from(Amount::from(target), keysets_info, true)
                .await?;
            if credit_fee_ppk == 0 {
                return Ok((summary, send_ref, 0));
            }
            let (inputs, ready) = match &send_ref.plan {
                SendPlan::Ready { proofs } => (proofs.clone(), true),
                SendPlan::NeedSwap { inputs, .. } => (inputs.clone(), false),
            };
            let proofs: Vec<Proof> = self.pdb.load_proofs(&inputs).await?.into_values().collect();
            if ready {
                let held: Vec<_> = proofs.iter().map(|p| (p.keyset_id, p.amount)).collect();
                let fee = credit_fee_on_top(base_amount, debit_in(&held)?, credit_fee_ppk)?;
                if base_amount.checked_add(fee) == Some(target) {
                    return Ok((summary, send_ref, fee));
                }
            }

            let order = payment_order(&proofs, keysets_info, true)?;
            let capacity = u64::from(sum_amounts(order.iter().map(|(_, amount)| *amount))?);
            let fee = credit_fee_on_top(base_amount, debit_in(&order)?, credit_fee_ppk)?;
            let full_amount = base_amount.checked_add(fee).ok_or_else(overflow)?;
            if full_amount <= capacity {
                let total = u64::from(sum_amounts(proofs.iter().map(|p| p.amount))?);
                if full_amount == total {
                    let (summary, send_ref) = self
                        .compute_send_costs_from(Amount::from(total), keysets_info, true)
                        .await?;
                    return Ok((summary, send_ref, fee));
                }
                let estimated_fee = Amount::from(total - capacity);
                summary.amount = Amount::from(full_amount);
                summary.fees.swap = estimated_fee;
                send_ref.target_amount = summary.amount;
                send_ref.plan = SendPlan::NeedSwap {
                    inputs,
                    target: summary.amount,
                    estimated_fee,
                    debit_first: true,
                };
                return Ok((summary, send_ref, fee));
            }
            target = target.max(capacity).checked_add(1).ok_or_else(overflow)?;
        }
    }

    /// Constructs the proofs of the blinded messages in `premint` that the signed amount covers.
    async fn mint_proofs(
        signatures: Vec<cdk00::BlindSignature>,
        premint: &cdk00::PreMintSecrets,
        client: &dyn ClowderMintConnector,
    ) -> Result<Vec<cdk00::Proof>> {
        let keyset = client.get_mint_keyset(premint.keyset_id.into()).await?;
        let signed = sum_amounts(signatures.iter().map(|signature| signature.amount))?;
        let blinds = issued(&premint.secrets, |blind| blind.amount.into(), signed.into());
        let answered = !signatures.is_empty()
            && signatures.len() == blinds.len()
            && signatures
                .iter()
                .zip(&blinds)
                .all(|(signature, blind)| signature.amount == blind.amount);
        if !answered {
            return Err(Error::Swap(format!(
                "mint returned {} signatures for {} blinded messages",
                signatures.len(),
                blinds.len()
            )));
        }
        signatures
            .into_iter()
            .zip(blinds)
            .map(|(signature, blind)| {
                Ok(bcr_common::core::signature::unblind_ecash_signature(
                    &keyset,
                    blind.clone(),
                    signature,
                )?)
            })
            .collect()
    }

    async fn mint_quote(
        &self,
        blinded_messages: Vec<cdk00::BlindedMessage>,
        wallet_key: cashu::PublicKey,
        amount: Option<bitcoin::Amount>,
        client: &dyn ClowderMintConnector,
    ) -> Result<(
        wire_mint::OnchainMintQuoteResponse,
        wire_mint::OnchainMintQuoteResponseBodyV1,
    )> {
        let request = wire_mint::OnchainMintQuoteRequest {
            blinded_messages: blinded_messages.clone(),
            wallet_key: *wallet_key,
            amount,
        };

        // Request mint quote
        let response = client.post_mint_quote_onchain(request).await?;

        bcr_common::core::signature::schnorr_verify_b64(
            &response.content,
            &response.commitment,
            &self.beta.alpha_id().x_only_public_key().0,
        )?;

        let body: wire_mint::OnchainMintQuoteResponseBodyV1 =
            bcr_common::core::signature::deserialize_borsh_msg(&response.content)?;

        if body.blinded_messages != blinded_messages {
            return Err(Error::MintingError(
                "blinded messages mismatch in mint quote response".to_string(),
            ));
        }
        Ok((response, body))
    }

    async fn keep_minted(&self, record: bcr_wallet_persistence::MintRecord) -> Result<()> {
        let summary = record.summary;
        self.mdb
            .store_mint(
                summary.quote_id,
                summary.amount,
                summary.address,
                summary.expiry,
                cdk00::PreMintSecrets::new(record.premint.keyset_id),
                record.content,
                record.commitment,
                record.ephemeral_secret,
            )
            .await?;
        Ok(())
    }

    async fn premint_denominations(
        &self,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: &dyn ClowderMintConnector,
    ) -> Result<(Counters<'_>, cdk00::PreMintSecrets)> {
        // find debit keyset
        let active_info = keysets_info
            .values()
            .filter(|info| self.holds(info) && info.active && info.final_expiry.is_none())
            .min_by_key(|info| info.id);
        let Some(active_info) = active_info else {
            return Err(Error::NoActiveKeyset);
        };
        let kid = active_info.id;
        let keyset = client.get_mint_keyset(kid).await?;
        let covered = sum_amounts(keyset.keys.keys().copied().map(Amount::from))?;
        let mut counters = Counters::new(self.pdb.as_ref());
        let premint = counters
            .premint_from_counter(&self.seed, kid, covered, &SplitTarget::None, &keyset)
            .await?;
        Ok((counters, premint))
    }

    /// Mints what the mint already signed for a reclaim whose answer never arrived.
    async fn reclaim_quote(
        &self,
        qid: Uuid,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<CheckPendingMintResult> {
        let record = self.mdb.load_mint(qid).await?;
        let wallet_key =
            secp256k1::Keypair::from_secret_key(secp256k1::SECP256K1, &record.ephemeral_secret);
        if quote_id(&wallet_key.public_key()) != qid {
            return Err(Error::MintingError(format!(
                "quote {qid} does not commit to its wallet key and cannot be reclaimed"
            )));
        }
        let unanswered = self.mdb.load_reclaim(qid).await?;
        if let Some(premint) = &unanswered
            && let Some(reclaimed) = self.restore_reclaim(qid, premint, client.as_ref()).await?
        {
            return Ok(reclaimed);
        }
        let retried = unanswered.is_some();
        let (mut counters, premint) = match unanswered {
            Some(premint) => (Counters::new(self.pdb.as_ref()), premint),
            None => {
                let (counters, premint) = self
                    .premint_denominations(keysets_info, client.as_ref())
                    .await?;
                counters.mark_sent().await?;
                self.mdb.store_reclaim(qid, premint.clone()).await?;
                (counters, premint)
            }
        };
        let request =
            wire_mint::OnchainMintReclaimRequest::new(qid, premint.blinded_messages(), &wallet_key);
        let response = match client.post_mint_onchain_reclaim(request).await {
            Ok(response) => response,
            Err(e) => {
                let rejected = matches!(
                    &e,
                    Error::ReqwestClient(e) if e.status().is_some_and(|status| status.is_client_error())
                );
                if !rejected {
                    return Err(e);
                }
                if retried
                    && let Some(reclaimed) =
                        self.restore_reclaim(qid, &premint, client.as_ref()).await?
                {
                    return Ok(reclaimed);
                }
                self.mdb.delete_reclaim(qid).await?;
                counters.release().await;
                return Err(e);
            }
        };
        let proofs = Self::mint_proofs(response.signatures, &premint, client.as_ref()).await?;
        let reclaimed = self.finish_reclaim(qid, proofs).await?;
        counters.keep().await?;
        Ok(reclaimed)
    }

    async fn restore_reclaim(
        &self,
        qid: Uuid,
        premint: &cdk00::PreMintSecrets,
        client: &dyn ClowderMintConnector,
    ) -> Result<Option<CheckPendingMintResult>> {
        let restored = client
            .post_restore(cashu::RestoreRequest {
                outputs: premint.blinded_messages(),
            })
            .await?;
        if restored.is_empty() {
            return Ok(None);
        }
        let keyset = client.get_mint_keyset(premint.keyset_id.into()).await?;
        let mut proofs = Vec::with_capacity(restored.len());
        for (output, signature) in restored {
            let blind = premint
                .secrets
                .iter()
                .find(|blind| blind.blinded_message.blinded_secret == output.blinded_secret)
                .filter(|blind| blind.amount == signature.amount)
                .ok_or_else(|| {
                    Error::MintingError(format!("unexpected restored output for quote {qid}"))
                })?;
            proofs.push(super::restore::unblind_verified(&keyset, blind, signature)?);
        }
        self.finish_reclaim(qid, proofs).await.map(Some)
    }

    async fn finish_reclaim(
        &self,
        qid: Uuid,
        proofs: Vec<cdk00::Proof>,
    ) -> Result<CheckPendingMintResult> {
        let (amount, ys) = self.store_minted_proofs(proofs).await?;
        self.mdb.delete_reclaim(qid).await?;
        Ok(CheckPendingMintResult {
            amount,
            fee: Amount::ZERO,
            ys,
        })
    }

    /// Persists the minted `proofs` into the wallet and returns their total and ys.
    async fn store_minted_proofs(
        &self,
        proofs: Vec<cdk00::Proof>,
    ) -> Result<(cashu::Amount, Vec<cashu::PublicKey>)> {
        let total_cashed_in = sum_amounts(proofs.iter().map(|proof| proof.amount))?;
        let mut ys = Vec::with_capacity(proofs.len());
        for proof in proofs.into_iter() {
            let y = proof.y()?;
            self.pdb.store_new(proof).await?;
            ys.push(y);
        }

        Ok((total_cashed_in, ys))
    }

    async fn check_pending_mint(
        &self,
        qid: Uuid,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<Option<CheckPendingMintResult>> {
        let record = self.mdb.load_mint(qid).await?;
        if record.premint.secrets.is_empty() {
            return Ok(None);
        }
        let mint_amount = Amount::from(record.summary.amount.to_sat());

        tracing::info!("Mint {qid} - attempting to mint..");
        let mint_req = wire_mint::OnchainMintRequest {
            quote: record.summary.quote_id,
            alpha_id: self.beta.alpha_id(),
        };
        match client.post_mint_onchain(mint_req).await {
            Ok(mint_response) => {
                let proofs =
                    Self::mint_proofs(mint_response.signatures, &record.premint, client.as_ref())
                        .await?;
                let (amount, ys) = self.store_minted_proofs(proofs).await?;

                self.keep_minted(record).await?;
                tracing::info!("Minted {qid} successfully for {amount} of {mint_amount}");
                Ok(Some(CheckPendingMintResult {
                    amount,
                    fee: Amount::ZERO,
                    ys,
                }))
            }
            Err(e) => {
                tracing::error!("Couldn't mint quote {qid}: {e}");
                Err(Error::MintingError(qid.to_string()))
            }
        }
    }
}

#[async_trait]
impl super::PocketApi for Pocket {
    async fn balance(
        &self,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    ) -> Result<PocketBalance> {
        let proofs: Vec<Proof> = self.pdb.list_unspent().await?.into_values().collect();
        super::balance_of(proofs.iter(), keysets_info)
    }

    async fn receive_proofs(
        &self,
        client: Arc<dyn ClowderMintConnector>,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        inputs: Vec<cdk00::Proof>,
        swap_config: SwapConfig,
    ) -> Result<(
        Amount,
        Vec<cdk01::PublicKey>,
        Option<bitcoin::secp256k1::schnorr::Signature>,
    )> {
        self.validate_keysets(keysets_info, &inputs)?;
        // storing proofs in pending state
        let mut proofs: HashMap<cdk01::PublicKey, cdk00::Proof> =
            HashMap::with_capacity(inputs.len());
        for input in inputs.into_iter() {
            let y = input.y()?;
            proofs.insert(y, input);
        }
        self.digest_committed(client, keysets_info, proofs, swap_config)
            .await
    }

    async fn prepare_send(
        &self,
        target: Amount,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    ) -> Result<SendSummary> {
        let (summary, send_ref) = self.compute_send_costs(target, keysets_info).await?;
        self.prepared_sends.insert(summary.request_id, send_ref);
        Ok(summary)
    }

    async fn send_proofs(
        &self,
        rid: Uuid,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
        swap_config: SwapConfig,
    ) -> Result<(HashMap<cdk01::PublicKey, cdk00::Proof>, super::Reservation)> {
        let send_ref = self
            .prepared_sends
            .take(rid)
            .ok_or(Error::NoPrepareRef(rid))?;
        send_proofs(
            send_ref.plan,
            keysets_info,
            send_ref.target_amount,
            &self.seed,
            self.pdb.as_ref(),
            &client,
            swap_config,
            self.beta.as_ref(),
            &self.in_flight,
        )
        .await
    }

    async fn restore_local_proofs(
        &self,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<RestoreSummary> {
        let mut total_recovered = RestoreSummary::default();
        for info in keysets_info.values().filter(|k| self.holds(k)) {
            total_recovered += restore::restore_keysetid(
                &self.seed,
                info.id,
                info.final_expiry.is_none(),
                &client,
                self.pdb.as_ref(),
            )
            .await?;
        }
        Ok(total_recovered)
    }

    async fn retain_migratable_proofs(
        &self,
        substitute: &HashSet<ecash::Id>,
    ) -> Result<Vec<cdk01::PublicKey>> {
        let mut migratable = Vec::new();
        for y in self.pdb.list_all().await? {
            let (proof, state) = self.pdb.load_proof(y).await?;
            if substitute.contains(&proof.keyset_id.into()) {
                continue;
            }
            if matches!(state, cdk07::State::Unspent | cdk07::State::PendingSpent) {
                migratable.push(y);
            } else {
                self.pdb.delete_proof(y).await?;
            }
        }
        Ok(migratable)
    }

    async fn return_proofs_to_send_for_offline_payment(
        &self,
        rid: Uuid,
    ) -> Result<(
        Amount,
        HashMap<cdk01::PublicKey, cdk00::Proof>,
        super::Reservation,
    )> {
        let send_ref = self
            .prepared_sends
            .take(rid)
            .ok_or(Error::NoPrepareRef(rid))?;
        return_proofs_to_send_for_offline_payment(send_ref.plan, self.pdb.as_ref(), &self.in_flight)
            .await
    }

    async fn swap_to_unlocked_substitute_proofs(
        &self,
        proofs: Vec<cdk00::Proof>,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        keysets: HashMap<ecash::Id, KeySet>,
        substitute_client: Arc<dyn ClowderMintConnector>,
        substitute_clowder_id: secp256k1::PublicKey,
        beta_provider: RandomBetaProvider,
        send_amount: Amount,
        swap_config: SwapConfig,
    ) -> Result<Vec<cashu::Proof>> {
        let total_amount = proofs.total_amount()?;
        let change_amount = total_amount.checked_sub(send_amount).ok_or_else(|| {
            Error::Swap(format!(
                "substitute proofs total {total_amount} is less than send amount {send_amount}"
            ))
        })?;

        let keysets_info: HashMap<cashu::Id, KeySetInfo> = keysets_info
            .iter()
            .map(|(id, info)| ((*id).into(), info.clone()))
            .collect();
        let swap_plan: BTreeMap<_, _> = prepare_swap(&proofs, &keysets_info)?.into_iter().collect();
        tracing::debug!(
            "Swapping to unlocked substitute proofs {swap_plan:?} - {change_amount} will be used for fees and stored temporarily as foreign mint proofs."
        );

        let attestation = beta_provider.attest(&proofs).await?;

        // prepare the premints
        let mut counters = Counters::for_inputs(self.pdb.as_ref(), &self.in_flight, &proofs)?;
        let mut premints: BTreeMap<ecash::Id, cdk00::PreMintSecrets> = BTreeMap::new();
        let mut remaining_payment = send_amount;
        // collect payments by kid, so we can reconstruct it after the swap
        let mut payment_targets_by_kid: HashMap<ecash::Id, Amount> = HashMap::new();

        for (kid, amount) in swap_plan {
            let keyset_payment_target = take_payment_target(amount, &mut remaining_payment)?;

            let target = if keyset_payment_target > Amount::ZERO {
                // used for our payment - needs to add up to our payment amount
                payment_targets_by_kid.insert(kid.into(), keyset_payment_target);
                SplitTarget::Value(keyset_payment_target)
            } else {
                // change - doesn't matter how we get it
                SplitTarget::default()
            };

            let kid: ecash::Id = kid.into();
            let premint = counters
                .premint_from_counter(&self.seed, kid, amount, &target, &keysets[&kid])
                .await?;
            premints.insert(kid, premint);
        }

        if remaining_payment != Amount::ZERO {
            counters.release().await;
            return Err(Error::Swap(format!(
                "swap plan cannot fund payment target {send_amount}, missing {remaining_payment}"
            )));
        }

        let blinds: Vec<cdk00::BlindedMessage> = premints
            .values()
            .flat_map(|premint| premint.blinded_messages())
            .collect();

        let ((signatures, mut premints), _) = super::committed_swap(
            substitute_client.as_ref(),
            None,
            proofs,
            blinds,
            &swap_config,
            premints.into_iter().collect(),
            attestation,
            &mut counters,
        )
        .await?;

        let mut on_target: Vec<cdk00::Proof> = Vec::new();
        let mut change_proofs: Vec<cdk00::Proof> = Vec::new();

        let mut sigs_by_kid: HashMap<ecash::Id, Vec<cdk00::BlindSignature>> = HashMap::new();
        for signature in signatures {
            sigs_by_kid
                .entry(signature.keyset_id.into())
                .and_modify(|v| v.push(signature.clone()))
                .or_insert_with(|| vec![signature]);
        }

        let mut selected_amount = Amount::ZERO;
        for (kid, sigs) in sigs_by_kid.into_iter() {
            let premint = premints.remove(&kid).expect("premint should be here");
            let keyset = keysets.get(&kid).expect("keyset should be here");
            let mut proofs = unblind_proofs(keyset, sigs, premint);

            // get payment amount for this keyset
            let keyset_target_amount = payment_targets_by_kid.remove(&kid).unwrap_or(Amount::ZERO);
            let mut selected_amount_per_keyset = Amount::ZERO;

            proofs.sort_by_key(|proof| std::cmp::Reverse(proof.amount));
            for proof in proofs {
                let amount = proof.amount;
                if selected_amount_per_keyset + amount <= keyset_target_amount {
                    selected_amount_per_keyset += amount;
                    selected_amount += amount;
                    on_target.push(proof);
                } else {
                    change_proofs.push(proof);
                }
            }

            if selected_amount_per_keyset != keyset_target_amount {
                return Err(Error::Swap(format!(
                    "did not select exact payment proofs for keyset {kid}: {selected_amount_per_keyset} / {keyset_target_amount}"
                )));
            }
        }

        if !change_proofs.is_empty() {
            let stored_change_amount = change_proofs.total_amount()?;

            tracing::debug!(
                "Storing {} unlocked change proofs for {stored_change_amount} for substitute {}",
                change_proofs.len(),
                substitute_client.mint_url()
            );
            for change_proof in change_proofs {
                let fmp = ForeignMintProof {
                    clowder_id: substitute_clowder_id,
                    proof: change_proof,
                    reason: ForeignMintProofReason::MintOffline,
                };
                if let Err(e) = self.pdb.store_foreign_mint_proof(fmp).await {
                    tracing::error!(
                        "Could not persist foreign mint proof for clowder_id {substitute_clowder_id}: {e}"
                    );
                }
            }
        }

        if selected_amount != send_amount {
            return Err(Error::Swap(format!(
                "did not select exact payment proofs for total amount: {selected_amount} / {send_amount}"
            )));
        }

        Ok(on_target)
    }

    async fn dev_mode_detailed_balance(
        &self,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    ) -> Result<HashMap<ecash::Id, (Option<u64>, Amount)>> {
        let proofs: Vec<Proof> = self.pdb.list_unspent().await?.into_values().collect();
        let infos = collect_keyset_infos_from_proofs(proofs.iter(), keysets_info)?;

        let mut balances: HashMap<ecash::Id, (Option<u64>, Amount)> = HashMap::new();

        for proof in proofs {
            let kid = proof.keyset_id.into();
            let info = infos.get(&kid).ok_or(Error::UnknownKeysetId(kid))?;

            let entry = balances
                .entry(kid)
                .or_insert((info.final_expiry, Amount::ZERO));

            entry.1 = add_amounts(entry.1, proof.amount)?;
        }

        Ok(balances)
    }

    async fn delete(&self) -> Result<()> {
        if let Err(e) = self.mdb.delete_repo().await {
            tracing::error!("Error deleting mint melt DB for pocket {e}")
        }

        if let Err(e) = self.pdb.delete_repo().await {
            tracing::error!("Error deleting proof DB for wallet {e}")
        }

        Ok(())
    }
}

#[async_trait]
impl UnitPocketApi for Pocket {
    fn with_beta_provider(&self, beta: Arc<dyn BetaProvider>) -> Box<dyn UnitPocketApi> {
        Box::new(Self {
            in_flight: self.in_flight.clone(),
            ..Self::new(
                self.unit.clone(),
                self.pdb.clone(),
                self.mdb.clone(),
                self.seed,
                beta,
            )
        })
    }

    async fn reclaim_proofs(
        &self,
        ys: &[cdk01::PublicKey],
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
        swap_config: SwapConfig,
    ) -> Result<Amount> {
        let pendings = self.pdb.load_proofs(ys).await?;
        let pendings_len = pendings.len();
        let (reclaimed, _) = self
            .digest_proofs(client, keysets_info, pendings, swap_config)
            .await?;
        tracing::debug!(
            "DbPocket::reclaim_proofs: pendings: {pendings_len} reclaimed: {reclaimed}"
        );
        Ok(reclaimed)
    }

    async fn recover_pending_stale_proofs(
        &self,
        pending_txs_ys: &[cashu::PublicKey],
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
        swap_config: SwapConfig,
    ) -> Result<Amount> {
        let now = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        self.prepared_melts
            .retain(|melt| melt.commitment.expiry > now);
        // remove pending transaction ys from pending proofs
        let mut pendings = self.pdb.list_pending().await?;
        let remove_set: HashSet<&cashu::PublicKey> = pending_txs_ys.iter().collect();
        pendings.retain(|k, _| !remove_set.contains(k));
        self.in_flight.exclude(&mut pendings);

        let req = cdk07::CheckStateRequest {
            ys: pendings.keys().cloned().collect(),
        };
        let states = client.post_check_state(req).await?;
        let mut to_digest = HashMap::new();
        for state in states.iter() {
            match state.state {
                cdk07::State::Spent => {
                    tracing::warn!(
                        "Pending Stale Proof returned as SPENT from Mint - not recovering and setting to SPENT"
                    );
                    if let Err(e) = self.pdb.mark_pending_as_spent(state.y).await {
                        tracing::error!(
                            "Error setting stale proof {} from Pending/PendingSpent to Spent: {e}",
                            state.y
                        )
                    }
                }
                cdk07::State::Unspent => {
                    // collect for digesting later
                    if let Some(proof) = pendings.get(&state.y) {
                        to_digest.insert(state.y, proof.to_owned());
                    }
                }
                cdk07::State::Pending => {
                    tracing::warn!(
                        "Pending Stale Proof returned as PENDING from Mint - not recovering"
                    );
                }
                cdk07::State::Reserved => {
                    tracing::warn!(
                        "Pending Stale Proof returned as RESERVED from Mint - not recovering"
                    );
                }
                cdk07::State::PendingSpent => {
                    tracing::warn!(
                        "Pending Stale Proof returned as PENDINGSPENT from Mint - not recovering"
                    );
                }
            }
        }
        if to_digest.is_empty() {
            return Ok(Amount::ZERO);
        }
        // attempt to recover the proofs collected for digesting
        let to_digest_ys: Vec<cashu::PublicKey> = to_digest.keys().cloned().collect();
        let (recovered, _) = self
            .digest_proofs(client, keysets_info, to_digest, swap_config)
            .await?;
        // if recovery successful, set previous proofs to spent
        for y in to_digest_ys.into_iter() {
            if let Err(e) = self.pdb.mark_pending_as_spent(y).await {
                tracing::error!(
                    "Error setting recovered stale proof {} from Pending/PendingSpent to Spent: {e}",
                    y
                )
            }
        }

        Ok(recovered)
    }

    async fn clean_up_spent_proofs(&self, client: Arc<dyn ClowderMintConnector>) -> Result<usize> {
        let mut cleaned_up = 0;
        let spent_proofs = self.pdb.list_spent().await?;
        let req = cdk07::CheckStateRequest {
            ys: spent_proofs.keys().cloned().collect(),
        };
        let states = client.post_check_state(req).await?;
        for state in states.iter() {
            match state.state {
                cdk07::State::Spent => {
                    // is spent - delete proof locally
                    if let Err(e) = self.pdb.delete_proof(state.y).await {
                        tracing::error!("Error deleting spent proof {}: {e}", state.y)
                    } else {
                        cleaned_up += 1;
                    }
                }
                _ => {
                    // other states - just log
                    tracing::warn!(
                        "Proof {} saved as SPENT, but got {} from Mint",
                        state.y,
                        state.state
                    );
                }
            }
        }
        Ok(cleaned_up)
    }

    async fn fetch_foreign_mint_proofs(&self) -> Result<Vec<ForeignMintProof>> {
        let foreign_mint_proofs = self.pdb.load_foreign_mint_proofs().await?;
        Ok(foreign_mint_proofs)
    }

    async fn delete_foreign_mint_proofs(
        &self,
        clowder_id: secp256k1::PublicKey,
        ys: Vec<cdk01::PublicKey>,
    ) {
        if let Err(e) = self.pdb.delete_foreign_mint_proofs(clowder_id, ys).await {
            tracing::error!("Could not delete foreign mint proof for {clowder_id}: {e}");
        }
    }

    async fn prepare_onchain_melt(
        &self,
        address: String,
        amount: u64,
        network_fee: u64,
        melt_fee: u64,
        credit_fee_ppk: u64,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
        swap_config: SwapConfig,
    ) -> Result<MeltSummary> {
        let parsed_address: bitcoin::Address<bitcoin::address::NetworkUnchecked> = address
            .parse()
            .map_err(|e| Error::MintingError(format!("invalid address: {e}")))?;

        // inputs need to cover amount + network_fee + melt_fee
        let full_amount = amount
            .checked_add(network_fee)
            .and_then(|a| a.checked_add(melt_fee))
            .ok_or_else(|| {
                Error::MintingError(format!(
                    "melt amount {amount} plus fees {network_fee} and {melt_fee} overflows"
                ))
            })?;
        let (send_summary, send_ref, credit_fee) = self
            .compute_melt_costs(full_amount, credit_fee_ppk, keysets_info)
            .await?;

        let (sending_proofs, reservation) = send_proofs(
            send_ref.plan,
            keysets_info,
            send_ref.target_amount,
            &self.seed,
            self.pdb.as_ref(),
            &client,
            swap_config.clone(),
            self.beta.as_ref(),
            &self.in_flight,
        )
        .await?;
        let sent_ys: Vec<cdk01::PublicKey> = sending_proofs.keys().cloned().collect();

        let quoted = async {
            let proofs: Vec<cashu::Proof> = sending_proofs.values().cloned().collect();
            let attestation = self.beta.attest(&proofs).await?;
            let quote_result = client
                .post_melt_quote_onchain(
                    proofs,
                    bitcoin::Amount::from_sat(amount),
                    bitcoin::Amount::from_sat(network_fee),
                    bitcoin::Amount::from_sat(melt_fee),
                    bitcoin::Amount::from_sat(credit_fee),
                    parsed_address,
                    swap_config.alpha_pk,
                    attestation,
                )
                .await?;
            let quote_id = quote_result.quote_id;
            let expiry = quote_result.expiry;
            let commitment = MeltCommitmentRecord {
                quote_id,
                expiry,
                commitment: quote_result.commitment,
                ephemeral_secret: quote_result.ephemeral_secret,
                body_content: quote_result.body_content,
            };
            tracing::debug!("Melt committed: {quote_id}");
            Ok::<_, Error>(commitment)
        }
        .await;

        let commitment = match quoted {
            Ok(commitment) => commitment,
            Err(e) => {
                for y in &sent_ys {
                    if let Err(revert_err) = self.pdb.revert_pendingspent_to_unspent(*y).await {
                        tracing::error!(
                            "failed to revert proof {y} to unspent after melt prepare failure: {revert_err}"
                        );
                    }
                }
                return Err(e);
            }
        };

        let mut summary = MeltSummary::new();
        summary.unit = self.unit.clone();
        summary.amount = Amount::from(amount);
        summary.expiry = commitment.expiry;
        summary.fees = TransactionFees {
            network: cashu::Amount::from(network_fee),
            // the target already held `melt_fee + credit_fee`, so this cannot overflow
            melt: cashu::Amount::from(melt_fee + credit_fee),
            swap: send_summary.fees.swap,
        };
        let melt_ref = MeltReference {
            rid: summary.request_id,
            commitment,
            reservation,
        };
        self.prepared_melts.insert(melt_ref.rid, melt_ref);
        Ok(summary)
    }

    async fn pay_onchain_melt(
        &self,
        rid: Uuid,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<(
        bitcoin::Txid,
        Uuid,
        HashMap<cdk01::PublicKey, cdk00::Proof>,
        super::Reservation,
    )> {
        let melt_ref = self
            .prepared_melts
            .take(rid)
            .ok_or(Error::NoPrepareRef(rid))?;

        let quote_id = melt_ref.commitment.quote_id;
        let body: wire_melt::MeltQuoteOnchainResponseBody =
            bcr_common::core::signature::deserialize_borsh_msg(&melt_ref.commitment.body_content)?;
        let input_ys: Vec<cashu::PublicKey> =
            body.inputs.inputs.iter().map(|fp| fp.y.into()).collect();
        let sending_proofs = self.pdb.load_proofs(&input_ys).await?;

        let inputs: Vec<cdk00::Proof> = sending_proofs.values().cloned().collect();
        let request = wire_melt::MeltOnchainRequest {
            quote: quote_id,
            inputs: inputs
                .into_iter()
                .map(ecash::Proof::try_from)
                .collect::<ecash::Result<_>>()?,
        };
        self.mdb.store_melt_commitment(melt_ref.commitment).await?;
        let response = client.post_melt_onchain(request).await?;

        Ok((
            response.txid,
            quote_id,
            sending_proofs,
            melt_ref.reservation,
        ))
    }

    async fn mint_onchain(
        &self,
        amount: bitcoin::Amount,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<MintSummary> {
        let (mut counters, premint) = self
            .premint_denominations(keysets_info, client.as_ref())
            .await?;

        let ephemeral_keypair =
            secp256k1::Keypair::new_global(&mut bitcoin::secp256k1::rand::thread_rng());
        let ephemeral_secret = secp256k1::SecretKey::from_keypair(&ephemeral_keypair);
        let wallet_key =
            cashu::PublicKey::from(secp256k1::PublicKey::from_keypair(&ephemeral_keypair));

        counters.mark_sent().await?;
        let quoted = self
            .mint_quote(
                premint.blinded_messages(),
                wallet_key,
                Some(amount),
                client.as_ref(),
            )
            .await;
        if matches!(&quoted, Err(e) if !e.may_have_been_received()) {
            counters.release().await;
        }
        let (mut response, mut body) = quoted?;
        counters.keep().await?;
        if body.payment_amount != amount {
            let split = issued(
                &premint.secrets,
                |blind| blind.amount.into(),
                amount.to_sat(),
            )
            .into_iter()
            .map(|blind| blind.blinded_message.clone())
            .collect();
            (response, body) = self
                .mint_quote(split, wallet_key, None, client.as_ref())
                .await?;
        } else if body.quote != quote_id(&wallet_key) {
            return Err(Error::MintingError(
                "quote id does not commit to the wallet key".to_string(),
            ));
        }
        if body.payment_amount != amount {
            return Err(Error::MintingError(
                "payment amount mismatch in mint quote response".to_string(),
            ));
        }

        let address: bitcoin::Address<bitcoin::address::NetworkUnchecked> = body
            .address
            .parse()
            .map_err(|e| Error::MintingError(format!("invalid address: {e}")))?;

        let mint_summary = MintSummary {
            quote_id: body.quote,
            amount: body.payment_amount,
            address: address.clone(),
            expiry: body.expiry,
        };

        self.mdb
            .store_mint(
                mint_summary.quote_id,
                mint_summary.amount,
                mint_summary.address.clone(),
                mint_summary.expiry,
                premint,
                response.content,
                response.commitment,
                ephemeral_secret,
            )
            .await?;
        Ok(mint_summary)
    }

    async fn check_pending_mints(
        &self,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<BTreeMap<Uuid, CheckPendingMintResult>> {
        let mint_ids = self.mdb.list_mints().await?;
        let mut res = BTreeMap::new();

        tracing::debug!("check pending mints for {} mints", mint_ids.len());
        for qid in mint_ids {
            match self.check_pending_mint(qid, client.clone()).await {
                Ok(Some(mint_res)) => {
                    res.insert(qid, mint_res);
                }
                Ok(None) => {} // nop
                Err(e) => {
                    tracing::error!("Error while checking pending mint for {qid}: {e}");
                }
            };
        }
        Ok(res)
    }

    async fn reclaim_mint(
        &self,
        qid: Uuid,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<CheckPendingMintResult> {
        let _reclaiming = self.reclaiming.lock().await;
        self.reclaim_quote(qid, keysets_info, client).await
    }

    async fn finish_reclaims(
        &self,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<Vec<(Uuid, CheckPendingMintResult)>> {
        let _reclaiming = self.reclaiming.lock().await;
        let mut reclaimed = Vec::new();
        for qid in self.mdb.list_mints().await? {
            if self.mdb.load_reclaim(qid).await?.is_none() {
                continue;
            }
            match self
                .reclaim_quote(qid, &HashMap::new(), client.clone())
                .await
            {
                Ok(result) => reclaimed.push((qid, result)),
                Err(e) => tracing::error!("Could not finish the reclaim of quote {qid}: {e}"),
            }
        }
        Ok(reclaimed)
    }

    async fn mint_quotes(&self) -> Result<Vec<MintQuote>> {
        let mut quotes = Vec::new();
        for qid in self.mdb.list_mints().await? {
            let record = self.mdb.load_mint(qid).await?;
            quotes.push(MintQuote {
                minted: record.premint.secrets.is_empty(),
                summary: record.summary,
            });
        }
        Ok(quotes)
    }

    async fn check_pending_commitments(
        &self,
        tstamp: u64,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<Vec<(Transaction, bitcoin::secp256k1::schnorr::Signature)>> {
        let commitments = self.pdb.list_commitments().await?;
        tracing::debug!(
            "check pending commitments for {} entries",
            commitments.len()
        );
        let mut received = Vec::new();
        if commitments.iter().all(|record| record.expiry >= tstamp) {
            return Ok(received);
        }
        let exchanges = self.pdb.list_exchange_records().await?;
        let mut lock_swaps = HashMap::new();
        for exchange in exchanges.iter() {
            if let Some(commitment) = lock_swap_commitment(exchange, &commitments) {
                lock_swaps.insert(commitment.commitment, exchange.locked_proofs.is_some());
            }
        }
        for record in commitments {
            let commitment = record.commitment;
            match lock_swaps.get(&commitment) {
                Some(false) => tracing::debug!(
                    "Keeping expired lock swap commitment {commitment} until its exchange is recovered",
                ),
                _ if record.expiry >= tstamp => {}
                Some(true) => {
                    tracing::warn!(
                        "Lock swap commitment {commitment} expired at {} (now: {tstamp}) - deleting record.",
                        record.expiry,
                    );
                    self.pdb.delete_commitment(commitment).await?;
                }
                None => {
                    tracing::warn!(
                        "Swap commitment {commitment} expired at {} (now: {tstamp}) - recovering record.",
                        record.expiry,
                    );
                    match self.recover_commitment(record, client.clone()).await {
                        Ok(tx) => received.extend(tx.map(|tx| (tx, commitment))),
                        Err(e) => {
                            tracing::error!("Recovering swap commitment {commitment} failed: {e}")
                        }
                    }
                }
            }
        }
        Ok(received)
    }

    async fn protest_mint(
        &self,
        qid: Uuid,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<ProtestResult> {
        let record = self.mdb.load_mint(qid).await?;

        let ephemeral_keypair =
            secp256k1::Keypair::from_secret_key(secp256k1::SECP256K1, &record.ephemeral_secret);
        let wallet_signature = super::sign_content_b64(&record.content, &ephemeral_keypair)?;

        let request = wire_mint::MintProtestRequest {
            alpha_id: self.beta.alpha_id(),
            quote_id: record.summary.quote_id,
            content: record.content.clone(),
            commitment: record.commitment,
            wallet_signature,
        };

        let request = &request;
        let premint = &record.premint;
        let alpha = &client;
        let outcome = super::protest_betas(self.beta.as_ref(), |beta_client| async move {
            match beta_client.post_protest_mint(request).await? {
                ProtestOutcome::Resolved(signatures) => {
                    let proofs = Self::mint_proofs(signatures, premint, alpha.as_ref()).await?;
                    Ok(ProtestOutcome::Resolved(proofs))
                }
                ProtestOutcome::Rabid => Ok(ProtestOutcome::Rabid),
                ProtestOutcome::Offline => Ok(ProtestOutcome::Offline),
            }
        })
        .await?;

        match outcome {
            ProtestOutcome::Resolved(proofs) => {
                let (amount, ys) = self.store_minted_proofs(proofs).await?;

                self.keep_minted(record).await?;

                tracing::info!("Protest resolved for {qid}, minted {amount}");
                Ok(ProtestResult {
                    status: wire_common::ProtestStatus::Resolved,
                    result: Some((amount, ys)),
                })
            }
            ProtestOutcome::Rabid => {
                tracing::warn!("Protest for {qid} returned rabid");
                Ok(ProtestResult {
                    status: wire_common::ProtestStatus::Rabid,
                    result: None,
                })
            }
            ProtestOutcome::Offline => {
                tracing::warn!("Protest for {qid} returned offline");
                Ok(ProtestResult {
                    status: wire_common::ProtestStatus::Offline,
                    result: None,
                })
            }
        }
    }

    async fn has_commitment(
        &self,
        commitment_sig: bitcoin::secp256k1::schnorr::Signature,
    ) -> Result<bool> {
        Ok(self
            .pdb
            .list_commitments()
            .await?
            .into_iter()
            .any(|record| record.commitment == commitment_sig))
    }

    async fn protest_swap(
        &self,
        commitment_sig: bitcoin::secp256k1::schnorr::Signature,
        alpha_client: Arc<dyn ClowderMintConnector>,
    ) -> Result<ProtestResult> {
        let protest = self.protest_committed(commitment_sig, alpha_client).await?;
        if matches!(protest.status, wire_common::ProtestStatus::Resolved) {
            self.pdb.delete_commitment(commitment_sig).await?;
        }
        Ok(protest)
    }

    async fn protest_melt(&self, quote_id: Uuid) -> Result<MeltProtestResult> {
        let record = self.mdb.load_melt_commitment(quote_id).await?;
        let ephemeral_keypair =
            secp256k1::Keypair::from_secret_key(secp256k1::SECP256K1, &record.ephemeral_secret);
        let wallet_signature = super::sign_content_b64(&record.body_content, &ephemeral_keypair)?;

        let body: wire_melt::MeltQuoteOnchainResponseBody =
            bcr_common::core::signature::deserialize_borsh_msg(&record.body_content)?;
        let ys: Vec<cashu::PublicKey> = body.inputs.inputs.iter().map(|fp| fp.y.into()).collect();
        let fees = TransactionFees {
            network: Amount::from(body.network_fee.to_sat()),
            melt: sum_amounts(
                [body.melt_fee, body.credit_fee]
                    .into_iter()
                    .map(|fee| Amount::from(fee.to_sat())),
            )?,
            ..Default::default()
        };
        let inputs = match self.pdb.load_proofs(&ys).await {
            Ok(inputs) => Some(
                crate::wallet::util::remove_dleq_from_proofs(inputs.into_values().collect())
                    .into_iter()
                    .map(ecash::Proof::try_from)
                    .collect::<ecash::Result<_>>()?,
            ),
            Err(_) => None,
        };

        let request = wire_melt::MeltProtestRequest {
            alpha_id: self.beta.alpha_id(),
            quote_id,
            content: record.body_content.clone(),
            commitment: record.commitment,
            wallet_signature,
            inputs,
        };

        let request = &request;
        let outcome = super::protest_betas(self.beta.as_ref(), |beta_client| async move {
            beta_client.post_protest_melt(request).await
        })
        .await?;

        match outcome {
            ProtestOutcome::Resolved(txid) => {
                for y in &ys {
                    if let Err(e) = self.pdb.mark_pending_as_spent(*y).await {
                        tracing::error!("failed to settle melt input {y} as spent: {e}");
                    }
                }
                self.mdb.delete_melt_commitment(quote_id).await?;
                tracing::info!("Melt protest resolved for {quote_id}");
                Ok(MeltProtestResult {
                    base: ProtestResult {
                        status: wire_common::ProtestStatus::Resolved,
                        result: Some((cashu::Amount::from(body.amount.to_sat()), ys)),
                    },
                    fees,
                    txid: Some(txid),
                })
            }
            ProtestOutcome::Rabid => {
                tracing::warn!("Melt protest for {quote_id} returned rabid");
                self.release_refused_inputs(&ys).await;
                Ok(MeltProtestResult {
                    base: ProtestResult {
                        status: wire_common::ProtestStatus::Rabid,
                        result: None,
                    },
                    fees: TransactionFees::default(),
                    txid: None,
                })
            }
            ProtestOutcome::Offline => {
                tracing::warn!("Melt protest for {quote_id} returned offline");
                Ok(MeltProtestResult {
                    base: ProtestResult {
                        status: wire_common::ProtestStatus::Offline,
                        result: None,
                    },
                    fees: TransactionFees::default(),
                    txid: None,
                })
            }
        }
    }

    async fn list_melt_commitments(&self) -> Result<Vec<(Uuid, u64)>> {
        let commitments = self.mdb.list_melt_commitments().await?;
        Ok(commitments
            .into_iter()
            .map(|r| (r.quote_id, r.expiry))
            .collect())
    }

    async fn lock_exchange(
        &self,
        mut record: ExchangeRecord,
        keysets: HashMap<ecash::Id, KeySet>,
        alpha_client: Arc<dyn ClowderMintConnector>,
        swap_config: SwapConfig,
        alpha_beta: Arc<dyn BetaProvider>,
    ) -> Result<Vec<Proof>> {
        self.pdb.store_exchange_record(record.clone()).await?;

        let blinds = record.blinded_messages();
        let attestation = alpha_beta.attest(&record.alpha_inputs).await?;
        let (inputs, commitment) = super::commit_swap(
            alpha_client.as_ref(),
            Some(self.pdb.as_ref()),
            record.alpha_inputs.clone(),
            blinds.clone(),
            &swap_config,
            record.premints.clone(),
            attestation,
        )
        .await?;
        let signatures = alpha_client
            .post_swap_committed(inputs, blinds, commitment)
            .await?;
        let locked = super::unblind_by_keyset(&record.premints, signatures, &keysets)?;

        record.locked_proofs = Some(locked.clone());
        self.pdb.store_exchange_record(record).await?;
        if let Err(e) = self.pdb.delete_commitment(commitment).await {
            tracing::warn!("Could not delete commitment after lock swap: {e}");
        }
        Ok(locked)
    }

    async fn delete_exchange_record(&self, hash_lock: Sha256) -> Result<()> {
        Ok(self.pdb.delete_exchange_record(hash_lock).await?)
    }

    async fn delete_swap_commitment(&self, commitment: bitcoin::secp256k1::schnorr::Signature) {
        super::delete_swap_commitment(self.pdb.as_ref(), commitment).await
    }

    fn exchange_key(&self, proofs: &[Proof]) -> Result<cashu::SecretKey> {
        super::exchange_key(&self.seed, proofs)
    }

    async fn refund_expired_exchanges(
        &self,
        tstamp: u64,
        client_factory: &ClientFactory,
    ) -> Result<usize> {
        let records = self.pdb.list_exchange_records().await?;
        if records.iter().all(|record| record.locktime >= tstamp) {
            return Ok(0);
        }
        let commitments = self.pdb.list_commitments().await?;
        let mut refunded = 0;
        for record in records
            .into_iter()
            .filter(|record| record.locktime < tstamp)
        {
            let hash_lock = record.hash_lock;
            match self
                .refund_exchange(record, &commitments, tstamp, client_factory)
                .await
            {
                Ok(true) => {
                    tracing::info!("Refunded exchange {hash_lock}");
                    refunded += 1;
                }
                Ok(false) => {}
                Err(e) => tracing::error!("Could not refund exchange {hash_lock}: {e}"),
            }
        }
        Ok(refunded)
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;
    use std::sync::Mutex;

    use super::*;
    use crate::{
        external::mint::{MeltQuoteResult, MockClowderMintConnector},
        pocket::{
            PocketApi,
            test_utils::tests::{mock_commitment_result, test_kinfos},
            unit::UnitPocketApi,
        },
    };
    use bcr_common::{core_tests, wire::mint::OnchainMintResponse};
    use bcr_wallet_persistence::{
        MockMintMeltRepository, MockPocketRepository,
        test_utils::tests::valid_payment_address_testnet,
    };
    use bitcoin::hashes::Hash as _;
    use mockall::predicate::*;

    use crate::pocket::test_utils::tests::{
        setup_attestation_mock, setup_commitment_mocks, test_beta_provider, test_swap_config,
    };

    fn pocket(pdb: Arc<dyn PocketRepository>, mdb: Arc<dyn MintMeltRepository>) -> super::Pocket {
        pocket_with_unit(CurrencyUnit::Sat, pdb, mdb)
    }

    fn pocket_with_unit(
        unit: CurrencyUnit,
        pdb: Arc<dyn PocketRepository>,
        mdb: Arc<dyn MintMeltRepository>,
    ) -> super::Pocket {
        let seed = bip39::Mnemonic::generate(bip39::WordCount::Words12)
            .unwrap()
            .to_seed("");

        super::Pocket::new(unit, pdb, mdb, seed, Arc::new(test_beta_provider()))
    }

    #[tokio::test]
    async fn restore_local_proofs_skips_keysets_in_other_units() {
        let (sat_info, _) = core_tests::generate_random_ecash_keyset();
        let (eur_info, _) = core_tests::generate_random_ecash_keyset();
        let sat = KeySetInfo::from(sat_info);
        let eur = KeySetInfo {
            unit: ecash::CurrencyUnit::new("eur").unwrap(),
            ..KeySetInfo::from(eur_info)
        };
        let sat_id: cashu::Id = sat.id.into();
        let keysets_info = HashMap::from([(sat.id, sat), (eur.id, eur)]);
        let mut client = MockClowderMintConnector::new();
        client
            .expect_post_restore()
            .withf(move |req| req.outputs.iter().all(|o| o.keyset_id == sat_id))
            .returning(|_| Ok(vec![]));
        let pocket = pocket(
            Arc::new(MockPocketRepository::new()),
            Arc::new(MockMintMeltRepository::new()),
        );

        pocket
            .restore_local_proofs(&keysets_info, Arc::new(client))
            .await
            .unwrap();
    }

    fn pocket_with_beta(
        pdb: Arc<dyn PocketRepository>,
        mdb: Arc<dyn MintMeltRepository>,
        betas: Vec<Arc<dyn crate::ClowderMintConnector>>,
        alpha_id: bitcoin::secp256k1::PublicKey,
    ) -> super::Pocket {
        let provider = crate::pocket::RandomBetaProvider::new(betas, alpha_id).unwrap();
        let unit = CurrencyUnit::Sat;
        let seed = bip39::Mnemonic::generate(bip39::WordCount::Words12)
            .unwrap()
            .to_seed("");
        super::Pocket::new(unit, pdb, mdb, seed, Arc::new(provider))
    }

    fn random_alpha_id() -> bitcoin::secp256k1::PublicKey {
        bitcoin::secp256k1::PublicKey::from_keypair(&bitcoin::secp256k1::Keypair::new_global(
            &mut secp256k1::rand::thread_rng(),
        ))
    }

    #[tokio::test]
    async fn retain_migratable_proofs_keeps_substitute_proofs() {
        let (_, alpha_keyset) = core_tests::generate_random_ecash_keyset();
        let (substitute_info, substitute_keyset) = core_tests::generate_random_ecash_keyset();
        let alpha = core_tests::generate_random_ecash_proofs(&alpha_keyset, &[Amount::from(8u64)])
            .remove(0);
        let substitute =
            core_tests::generate_random_ecash_proofs(&substitute_keyset, &[Amount::from(8u64)])
                .remove(0);
        let alpha_y = alpha.y().unwrap();
        let substitute_y = substitute.y().unwrap();
        let mut pdb = MockPocketRepository::new();
        pdb.expect_list_all()
            .returning(move || Ok(vec![alpha_y, substitute_y]));
        pdb.expect_load_proof().returning(move |y| {
            let proof = if y == alpha_y {
                alpha.clone()
            } else {
                substitute.clone()
            };
            Ok((proof, cdk07::State::Unspent))
        });
        pdb.expect_delete_proof().never();

        let pocket = pocket(Arc::new(pdb), Arc::new(MockMintMeltRepository::new()));
        let migratable = pocket
            .retain_migratable_proofs(&HashSet::from([substitute_info.id]))
            .await
            .unwrap();
        assert_eq!(migratable, vec![alpha_y]);
    }

    #[tokio::test]
    async fn debit_balance() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let amounts = [Amount::from(8u64), Amount::from(16u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        let mut pdb = MockPocketRepository::new();
        let mdb = MockMintMeltRepository::new();

        let proofs_clone = proofs.clone();
        pdb.expect_list_unspent().times(1).returning(move || {
            let mut map = HashMap::new();
            map.insert(proofs_clone[0].y().unwrap(), proofs_clone[0].clone());
            map.insert(proofs_clone[1].y().unwrap(), proofs_clone[1].clone());
            Ok(map)
        });

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let balance = pocket.balance(&k_infos).await.expect("balance works");
        assert_eq!(balance.credit, Amount::ZERO);
        assert_eq!(balance.debit, Amount::from(24u64))
    }

    #[tokio::test]
    async fn credit_balance_keyset_expiring_in_future() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let mut k_info = KeySetInfo::from(info);
        k_info.final_expiry = Some(
            (time::OffsetDateTime::now_utc() + time::Duration::days(1)).unix_timestamp() as u64,
        );

        let mut k_infos = HashMap::new();
        k_infos.insert(k_info.id, k_info);
        let amounts = [Amount::from(8u64), Amount::from(16u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        let mut pdb = MockPocketRepository::new();
        let mdb = MockMintMeltRepository::new();

        let proofs_clone = proofs.clone();
        pdb.expect_list_unspent().times(1).returning(move || {
            let mut map = HashMap::new();
            map.insert(proofs_clone[0].y().unwrap(), proofs_clone[0].clone());
            map.insert(proofs_clone[1].y().unwrap(), proofs_clone[1].clone());
            Ok(map)
        });

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let balance = pocket.balance(&k_infos).await.expect("balance works");

        assert_eq!(balance.debit, Amount::ZERO);
        assert_eq!(balance.credit, Amount::from(24u64));
    }

    #[tokio::test]
    async fn credit_balance_keyset_expiring_earlier_today() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let mut k_info = KeySetInfo::from(info);
        let earlier_today = time::OffsetDateTime::now_utc()
            .date()
            .with_hms(0, 0, 1)
            .unwrap()
            .assume_utc()
            .unix_timestamp() as u64;

        k_info.final_expiry = Some(earlier_today);

        let mut k_infos = HashMap::new();
        k_infos.insert(k_info.id, k_info);
        let amounts = [Amount::from(8u64), Amount::from(16u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        let mut pdb = MockPocketRepository::new();
        let mdb = MockMintMeltRepository::new();

        let proofs_clone = proofs.clone();
        pdb.expect_list_unspent().times(1).returning(move || {
            let mut map = HashMap::new();
            map.insert(proofs_clone[0].y().unwrap(), proofs_clone[0].clone());
            map.insert(proofs_clone[1].y().unwrap(), proofs_clone[1].clone());
            Ok(map)
        });

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let balance = pocket.balance(&k_infos).await.expect("balance works");

        assert_eq!(balance.debit, Amount::ZERO);
        assert_eq!(balance.credit, Amount::from(24u64));
    }

    #[tokio::test]
    async fn mixed_credit_and_debit_balance() {
        let (info_debit, keyset_debit) = core_tests::generate_random_ecash_keyset();
        let (info_credit, keyset_credit) = core_tests::generate_random_ecash_keyset();

        let mut ks_debit = KeySetInfo::from(info_debit);
        // yesterday → debit
        ks_debit.final_expiry = Some(
            (time::OffsetDateTime::now_utc() - time::Duration::days(1)).unix_timestamp() as u64,
        );

        let mut ks_credit = KeySetInfo::from(info_credit);
        // tomorrow → credit
        ks_credit.final_expiry = Some(
            (time::OffsetDateTime::now_utc() + time::Duration::days(1)).unix_timestamp() as u64,
        );

        let mut k_infos = HashMap::new();
        k_infos.insert(ks_debit.id, ks_debit);
        k_infos.insert(ks_credit.id, ks_credit);

        let debit_amount = Amount::from(8u64);
        let credit_amount = Amount::from(16u64);

        let proofs_debit = core_tests::generate_random_ecash_proofs(&keyset_debit, &[debit_amount]);
        let proofs_credit =
            core_tests::generate_random_ecash_proofs(&keyset_credit, &[credit_amount]);

        let mut pdb = MockPocketRepository::new();
        let mdb = MockMintMeltRepository::new();

        let p_debit = proofs_debit[0].clone();
        let p_credit = proofs_credit[0].clone();

        pdb.expect_list_unspent().times(1).returning(move || {
            let mut map = HashMap::new();
            map.insert(p_debit.y().unwrap(), p_debit.clone());
            map.insert(p_credit.y().unwrap(), p_credit.clone());
            Ok(map)
        });

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let balance = pocket.balance(&k_infos).await.expect("balance works");

        assert_eq!(balance.debit, debit_amount);
        assert_eq!(balance.credit, credit_amount);
    }

    #[tokio::test]
    async fn receive_proofs_into_pocket() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let k_infos = test_kinfos(info);
        let amounts = [Amount::from(8u64), Amount::from(16u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);

        let mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();
        let cloned_keyset = keyset.clone();
        connector
            .expect_get_mint_keyset()
            .times(1)
            .with(eq(kid))
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&cloned_keyset, None)));
        pdb.expect_reserve_counter()
            .times(1)
            .with(eq(kid), eq(2))
            .returning(|_, _| Ok(0));
        setup_commitment_mocks(&mut connector, &mut pdb);
        connector
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outp, _| {
                let amounts = outp.iter().map(|b| b.amount).collect::<Vec<_>>();
                let signatures = core_tests::generate_ecash_signatures(&keyset, &amounts);
                Ok(signatures)
            });
        pdb.expect_store_new().times(2).returning(|p| {
            let y = p.y().expect("Hash to curve should not fail");
            Ok(y)
        });
        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let (cashed, _, commitment) = pocket
            .receive_proofs(Arc::new(connector), &k_infos, proofs, test_swap_config())
            .await
            .unwrap();
        assert_eq!(cashed, Amount::from(24u64));
        pocket.delete_swap_commitment(commitment.unwrap()).await;
    }

    fn in_memory_pdb() -> Arc<bcr_wallet_persistence::redb::pocket::PocketDB> {
        Arc::new(
            bcr_wallet_persistence::test_utils::tests::in_memory_pocket_db(
                &bcr_wallet_persistence::test_utils::tests::wallet_id(),
                CurrencyUnit::Sat,
            ),
        )
    }

    #[tokio::test]
    async fn receive_retry_resumes_stored_commitment() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let amounts = [Amount::from(8u64), Amount::from(16u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        let pdb = in_memory_pdb();

        let mut connector = MockClowderMintConnector::new();
        let mint_keyset = bcr_wallet_core::util::to_keyset(&keyset, None);
        connector
            .expect_get_mint_keyset()
            .returning(move |_| Ok(mint_keyset.clone()));
        let committed = Arc::new(Mutex::new(None));
        let record = committed.clone();
        connector.expect_post_swap_commitment().times(1).returning(
            move |inputs, outputs, _, _, _| {
                let mut result = mock_commitment_result();
                result.inputs_ys = inputs.iter().map(|p| p.y().unwrap()).collect();
                result.outputs = outputs.clone();
                *record.lock().unwrap() = Some((outputs, result.commitment));
                Ok(result)
            },
        );
        let mut attempts = 0;
        connector
            .expect_post_swap_committed()
            .times(2)
            .returning(move |_, outputs, commitment| {
                attempts += 1;
                if attempts == 1 {
                    return Err(Error::MintClientServiceUnavailable("lost".to_string()));
                }
                assert_eq!(
                    *committed.lock().unwrap(),
                    Some((outputs.clone(), commitment))
                );
                Ok(outputs
                    .iter()
                    .map(|bm| bcr_common::core::signature::sign_ecash(&keyset, bm).unwrap())
                    .collect())
            });

        connector
            .expect_post_check_state()
            .returning(|req| Ok(proof_states(req, &HashSet::new())));
        let connector: Arc<dyn ClowderMintConnector> = Arc::new(connector);
        let pocket = pocket(pdb.clone(), Arc::new(MockMintMeltRepository::new()));
        let tx = receive_tx(Amount::from(24u64));
        pocket
            .receive_proofs(
                connector.clone(),
                &k_infos,
                proofs.clone(),
                SwapConfig {
                    transaction: Some(tx.clone()),
                    ..test_swap_config()
                },
            )
            .await
            .expect_err("the swap response is lost");
        let (cashed, _, commitment) = pocket
            .receive_proofs(connector, &k_infos, proofs, test_swap_config())
            .await
            .unwrap();

        assert_eq!(cashed, Amount::from(24u64));
        let stored = pdb.list_commitments().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].transaction.as_ref().map(|tx| tx.id), Some(tx.id));
        pocket.delete_swap_commitment(commitment.unwrap()).await;
        assert!(pdb.list_commitments().await.unwrap().is_empty());
        let unspent = pdb.list_unspent().await.unwrap();
        assert_eq!(
            unspent
                .into_values()
                .collect::<Vec<_>>()
                .total_amount()
                .unwrap(),
            cashed
        );
    }

    #[tokio::test]
    async fn receive_retry_recovers_proofs_whose_store_failed() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let amounts = [Amount::from(8u64), Amount::from(16u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);

        let commitments = Arc::new(Mutex::new(Vec::new()));
        let stored = Arc::new(Mutex::new(Vec::<cdk00::Proof>::new()));
        let mut pdb = MockPocketRepository::new();
        pdb.expect_reserve_counter().returning(|_, _| Ok(0));
        pdb.expect_release_counter().returning(|_, _, _| Ok(()));
        let records = commitments.clone();
        pdb.expect_mark_reservations_sent().returning(|_| Ok(()));
        pdb.expect_clear_reservations().returning(|_| Ok(()));
        pdb.expect_store_commitment()
            .times(1)
            .returning(move |record| {
                records.lock().unwrap().push(record);
                Ok(())
            });
        let records = commitments.clone();
        pdb.expect_list_commitments()
            .returning(move || Ok(records.lock().unwrap().clone()));
        let records = commitments.clone();
        pdb.expect_delete_commitment().returning(move |commitment| {
            records
                .lock()
                .unwrap()
                .retain(|r| r.commitment != commitment);
            Ok(())
        });
        let db_proofs = stored.clone();
        let mut stores = 0;
        pdb.expect_store_new().returning(move |proof| {
            stores += 1;
            if stores == 2 {
                return Err(bcr_wallet_persistence::error::Error::BorshSerialization(
                    "simulated store failure".to_string(),
                ));
            }
            let y = proof.y().unwrap();
            db_proofs.lock().unwrap().push(proof);
            Ok(y)
        });

        let mut connector = MockClowderMintConnector::new();
        let mint_keyset = bcr_wallet_core::util::to_keyset(&keyset, None);
        connector
            .expect_get_mint_keyset()
            .returning(move |_| Ok(mint_keyset.clone()));
        connector.expect_post_swap_commitment().times(1).returning(
            move |inputs, outputs, _, _, _| {
                let mut result = mock_commitment_result();
                result.inputs_ys = inputs.iter().map(|p| p.y().unwrap()).collect();
                result.outputs = outputs;
                Ok(result)
            },
        );
        let signer = keyset.clone();
        let mut swaps = 0;
        connector
            .expect_post_swap_committed()
            .times(2)
            .returning(move |_, outputs, _| {
                swaps += 1;
                if swaps == 2 {
                    return Err(Error::MintClientBadRequest("commitment spent".to_string()));
                }
                Ok(outputs
                    .iter()
                    .map(|bm| bcr_common::core::signature::sign_ecash(&signer, bm).unwrap())
                    .collect())
            });
        connector
            .expect_post_restore()
            .times(1)
            .returning(move |req| {
                Ok(req
                    .outputs
                    .into_iter()
                    .map(|bm| {
                        let signature =
                            bcr_common::core::signature::sign_ecash(&keyset, &bm).unwrap();
                        (bm, signature)
                    })
                    .collect())
            });
        let spent = Arc::new(Mutex::new(HashSet::new()));
        let spent_ys = spent.clone();
        connector
            .expect_post_check_state()
            .times(1)
            .returning(move |req| Ok(proof_states(req, &spent_ys.lock().unwrap())));

        let connector: Arc<dyn ClowderMintConnector> = Arc::new(connector);
        let pocket = pocket(Arc::new(pdb), Arc::new(MockMintMeltRepository::new()));
        pocket
            .receive_proofs(
                connector.clone(),
                &k_infos,
                proofs.clone(),
                test_swap_config(),
            )
            .await
            .expect_err("storing the second proof fails");
        assert_eq!(commitments.lock().unwrap().len(), 1);

        let spent_proof = stored.lock().unwrap().pop().unwrap();
        spent.lock().unwrap().insert(spent_proof.y().unwrap());
        let (cashed, _, commitment) = pocket
            .receive_proofs(connector, &k_infos, proofs, test_swap_config())
            .await
            .unwrap();

        assert_eq!(cashed + spent_proof.amount, Amount::from(24u64));
        pocket.delete_swap_commitment(commitment.unwrap()).await;
        assert!(commitments.lock().unwrap().is_empty());
        let stored = stored.lock().unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].amount, cashed);
    }

    #[tokio::test]
    async fn receive_releases_counters_only_when_the_mint_rejects_the_inputs() {
        use bcr_common::{
            client::mint::{BRError, Error as MintError},
            wire::clowder::ClowderRejection,
        };
        let rejection = |r: ClowderRejection| {
            Error::Mint(MintError::InvalidRequest(BRError::Clowder(
                serde_json::to_value(r).unwrap(),
            )))
        };
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let k_infos = test_kinfos(info);
        let cases = [
            (rejection(ClowderRejection::AlreadySpent { index: 0 }), true),
            (
                rejection(ClowderRejection::DuplicateSignature { index: 0 }),
                false,
            ),
            (rejection(ClowderRejection::OutputsReserved), false),
            (
                Error::MintClientInternal("operation timed out".into()),
                false,
            ),
        ];
        for (error, released) in cases {
            let mut connector = MockClowderMintConnector::new();
            let mint_keyset = bcr_wallet_core::util::to_keyset(&keyset, None);
            connector
                .expect_get_mint_keyset()
                .returning(move |_| Ok(mint_keyset.clone()));
            let mut error = Some(error);
            connector
                .expect_post_swap_commitment()
                .returning(move |_, _, _, _, _| Err(error.take().unwrap()));
            let pdb = in_memory_pdb();
            let proofs = core_tests::generate_random_ecash_proofs(
                &keyset,
                &[Amount::from(1u64), Amount::from(2u64)],
            );
            pocket(pdb.clone(), Arc::new(MockMintMeltRepository::new()))
                .receive_proofs(Arc::new(connector), &k_infos, proofs, test_swap_config())
                .await
                .expect_err("commitment fails");
            let tip = pdb.reserve_counter(kid, 0).await.unwrap();
            assert_eq!(tip == 0, released, "tip {tip}");
        }
    }

    fn commit_timeout_connector(
        keyset: &ecash::MintKeySet,
        failures: usize,
    ) -> Arc<dyn ClowderMintConnector> {
        let mut connector = MockClowderMintConnector::new();
        let mint_keyset = bcr_wallet_core::util::to_keyset(keyset, None);
        connector
            .expect_get_mint_keyset()
            .returning(move |_| Ok(mint_keyset.clone()));
        let mut commits = 0;
        connector
            .expect_post_swap_commitment()
            .returning(move |inputs, outputs, _, _, _| {
                commits += 1;
                if commits <= failures {
                    return Err(Error::MintClientServiceUnavailable(
                        "operation timed out".to_string(),
                    ));
                }
                let mut result = mock_commitment_result();
                result.inputs_ys = inputs.iter().map(|p| p.y().unwrap()).collect();
                result.outputs = outputs;
                Ok(result)
            });
        let signer = keyset.clone();
        connector
            .expect_post_swap_committed()
            .returning(move |_, outputs, _| {
                Ok(outputs
                    .iter()
                    .map(|bm| bcr_common::core::signature::sign_ecash(&signer, bm).unwrap())
                    .collect())
            });
        Arc::new(connector)
    }

    fn seeded_pocket(
        pdb: Arc<dyn PocketRepository>,
        seed: bcr_wallet_core::types::Seed,
    ) -> super::Pocket {
        super::Pocket::new(
            CurrencyUnit::Sat,
            pdb,
            Arc::new(MockMintMeltRepository::new()),
            seed,
            Arc::new(test_beta_provider()),
        )
    }

    fn test_seed() -> bcr_wallet_core::types::Seed {
        bip39::Mnemonic::generate(bip39::WordCount::Words12)
            .unwrap()
            .to_seed("")
    }

    #[tokio::test]
    async fn commit_failure_releases_counters_to_the_retry() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let k_infos = test_kinfos(info);
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[Amount::from(8u64), Amount::from(16u64)],
        );
        let connector = commit_timeout_connector(&keyset, 5);
        let pdb = in_memory_pdb();
        let pocket = seeded_pocket(pdb.clone(), test_seed());
        for _ in 0..5 {
            pocket
                .receive_proofs(
                    connector.clone(),
                    &k_infos,
                    proofs.clone(),
                    test_swap_config(),
                )
                .await
                .expect_err("the commitment times out");
        }
        assert_eq!(pdb.reserve_counter(kid, 0).await.unwrap(), 2);
        let (cashed, _, _) = pocket
            .receive_proofs(connector, &k_infos, proofs, test_swap_config())
            .await
            .unwrap();
        assert_eq!(cashed, Amount::from(24u64));
        assert_eq!(pdb.reserve_counter(kid, 0).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn receive_releases_counters_when_the_stored_commitment_lookup_fails() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let mut pdb = MockPocketRepository::new();
        pdb.expect_reserve_counter().returning(|_, _| Ok(0));
        pdb.expect_release_counter()
            .times(1)
            .returning(|_, _, _| Ok(()));
        pdb.expect_list_commitments().returning(|| {
            Err(bcr_wallet_persistence::error::Error::BorshSerialization(
                "simulated lookup failure".to_string(),
            ))
        });
        let mut connector = MockClowderMintConnector::new();
        let mint_keyset = bcr_wallet_core::util::to_keyset(&keyset, None);
        connector
            .expect_get_mint_keyset()
            .returning(move |_| Ok(mint_keyset.clone()));
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(1u64)]);
        pocket(Arc::new(pdb), Arc::new(MockMintMeltRepository::new()))
            .receive_proofs(Arc::new(connector), &k_infos, proofs, test_swap_config())
            .await
            .expect_err("lookup fails");
    }

    fn receive_tx(amount: Amount) -> Transaction {
        Transaction {
            id: Uuid::new_v4(),
            mint_url: cashu::MintUrl::from_str("https://mint.example").unwrap(),
            direction: bcr_common::cdk_common::wallet::TransactionDirection::Incoming,
            fees: TransactionFees::default(),
            amount,
            memo: None,
            payment_type: bcr_wallet_core::types::PaymentType::Contact,
            status: bcr_wallet_core::types::TransactionStatus::Settled,
            tstamp: 123,
            unit: CurrencyUnit::Sat,
            ys: vec![],
            quote_id: None,
            payment_request_id: None,
            btc_tx_id: None,
            nostr_event_id: None,
            contact_node_id: None,
            linked_txs: vec![],
        }
    }

    fn expired_commitment(
        keyset: &ecash::MintKeySet,
        with_input_proofs: bool,
    ) -> bcr_wallet_persistence::SwapCommitmentRecord {
        let kid = keyset.id;
        let premint = cashu::PreMintSecrets::random(
            kid.into(),
            Amount::from(8u64),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&bcr_wallet_core::util::to_keyset(
                keyset, None,
            )),
        )
        .unwrap();
        let input_proofs = core_tests::generate_random_ecash_proofs(keyset, &[Amount::from(8u64)]);
        let result = mock_commitment_result();
        bcr_wallet_persistence::SwapCommitmentRecord {
            inputs: input_proofs.iter().map(|p| p.y().unwrap()).collect(),
            outputs: premint.blinded_messages(),
            expiry: 0,
            commitment: result.commitment,
            ephemeral_secret: result.ephemeral_secret,
            body_content: result.body_content,
            wallet_key: result.wallet_key,
            premints: HashMap::from([(kid, premint)]),
            input_proofs: if with_input_proofs {
                input_proofs
            } else {
                vec![]
            },
            transaction: None,
        }
    }

    fn proof_states(
        request: cashu::CheckStateRequest,
        spent: &HashSet<cdk01::PublicKey>,
    ) -> Vec<cashu::ProofState> {
        request
            .ys
            .into_iter()
            .map(|y| cashu::ProofState {
                y,
                state: if spent.contains(&y) {
                    cashu::State::Spent
                } else {
                    cashu::State::Unspent
                },
                witness: None,
            })
            .collect()
    }

    #[tokio::test]
    async fn expired_commitment_without_input_proofs_is_deleted_when_nothing_restored() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let pdb = in_memory_pdb();
        pdb.store_commitment(expired_commitment(&keyset, false))
            .await
            .unwrap();

        let mut connector = MockClowderMintConnector::new();
        connector
            .expect_post_restore()
            .times(1)
            .returning(|_| Ok(vec![]));
        let mut beta = MockClowderMintConnector::new();
        beta.expect_post_protest_swap().never();
        let alpha_id = secp256k1::PublicKey::from_keypair(&secp256k1::Keypair::new_global(
            &mut secp256k1::rand::thread_rng(),
        ));
        let pocket = pocket_with_beta(
            pdb.clone(),
            Arc::new(MockMintMeltRepository::new()),
            vec![Arc::new(beta)],
            alpha_id,
        );
        pocket
            .check_pending_commitments(1, Arc::new(connector))
            .await
            .unwrap();

        assert!(pdb.list_commitments().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn expired_receive_commitments_recover_without_local_inputs() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let mint_keyset = bcr_wallet_core::util::to_keyset(&keyset, None);
        let pdb = in_memory_pdb();

        let mut records = Vec::new();
        for _ in 0..2 {
            let record = expired_commitment(&keyset, true);
            pdb.store_commitment(record.clone()).await.unwrap();
            records.push(record);
        }
        let (offline, executed) = (records[0].commitment, records[1].clone());

        let mut connector = MockClowderMintConnector::new();
        let mut keyset_calls = 0;
        connector.expect_get_mint_keyset().returning(move |_| {
            keyset_calls += 1;
            if keyset_calls == 1 {
                return Err(bcr_common::client::mint::Error::Internal(
                    "lost".to_string(),
                ));
            }
            Ok(mint_keyset.clone())
        });
        let executed_inputs = executed.inputs.clone();
        connector
            .expect_post_swap_committed()
            .times(4)
            .returning(move |inputs, _, commitment| {
                if commitment == offline {
                    return Err(Error::Mint(
                        bcr_common::client::mint::Error::ServiceUnavailable(
                            bcr_common::client::mint::SUError::Unknown,
                        ),
                    ));
                }
                let ys: Vec<_> = inputs.iter().map(|p| p.y().unwrap()).collect();
                assert_eq!(ys, executed_inputs);
                Err(Error::MintClientBadRequest("already spent".to_string()))
            });
        connector
            .expect_post_restore()
            .times(2)
            .returning(move |req| {
                Ok(req
                    .outputs
                    .into_iter()
                    .map(|bm| {
                        let signature =
                            bcr_common::core::signature::sign_ecash(&keyset, &bm).unwrap();
                        (bm, signature)
                    })
                    .collect())
            });
        connector
            .expect_post_check_state()
            .times(2)
            .returning(|req| Ok(proof_states(req, &HashSet::new())));

        let connector: Arc<dyn ClowderMintConnector> = Arc::new(connector);
        let pocket = pocket(pdb.clone(), Arc::new(MockMintMeltRepository::new()));
        pocket
            .check_pending_commitments(1, connector.clone())
            .await
            .unwrap();
        assert_eq!(pdb.list_commitments().await.unwrap().len(), 2);
        assert!(pdb.list_unspent().await.unwrap().is_empty());
        pocket
            .check_pending_commitments(1, connector)
            .await
            .unwrap();

        let remaining = pdb.list_commitments().await.unwrap();
        assert_eq!(
            remaining.iter().map(|r| r.commitment).collect::<Vec<_>>(),
            vec![offline]
        );
        let unspent = pdb.list_unspent().await.unwrap();
        assert_eq!(
            unspent
                .into_values()
                .collect::<Vec<_>>()
                .total_amount()
                .unwrap(),
            Amount::from(8u64)
        );
    }

    #[tokio::test]
    async fn expired_receive_commitment_is_kept_and_returns_its_transaction() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let mint_keyset = bcr_wallet_core::util::to_keyset(&keyset, None);
        let pdb = in_memory_pdb();
        let mut record = expired_commitment(&keyset, true);
        record.transaction = Some(receive_tx(Amount::from(10u64)));
        pdb.store_commitment(record.clone()).await.unwrap();

        let mut connector = MockClowderMintConnector::new();
        connector
            .expect_get_mint_keyset()
            .returning(move |_| Ok(mint_keyset.clone()));
        connector
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outputs, _| {
                Ok(outputs
                    .iter()
                    .map(|bm| bcr_common::core::signature::sign_ecash(&keyset, bm).unwrap())
                    .collect())
            });
        connector
            .expect_post_check_state()
            .returning(|req| Ok(proof_states(req, &HashSet::new())));
        let received = pocket(pdb.clone(), Arc::new(MockMintMeltRepository::new()))
            .check_pending_commitments(1, Arc::new(connector))
            .await
            .unwrap();

        let [(tx, commitment)] = received.as_slice() else {
            panic!("one receive recovered");
        };
        assert_eq!(*commitment, record.commitment);
        assert_eq!(tx.ys, record.inputs);
        assert_eq!(tx.fees.swap, Amount::from(2u64));
        assert_eq!(pdb.list_commitments().await.unwrap().len(), 1);
        assert_eq!(pdb.list_unspent().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn recovered_receive_whose_proofs_are_spent_keeps_its_swap_fee() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let pdb = in_memory_pdb();
        let mut record = expired_commitment(&keyset, true);
        record.transaction = Some(receive_tx(Amount::from(10u64)));
        pdb.store_commitment(record.clone()).await.unwrap();

        let mut connector = MockClowderMintConnector::new();
        connector
            .expect_post_swap_committed()
            .returning(|_, _, _| Err(Error::MintClientBadRequest("already spent".to_string())));
        connector.expect_post_restore().returning(move |req| {
            Ok(req
                .outputs
                .into_iter()
                .map(|bm| {
                    let signature = bcr_common::core::signature::sign_ecash(&keyset, &bm).unwrap();
                    (bm, signature)
                })
                .collect())
        });
        connector.expect_post_check_state().returning(|req| {
            let spent = req.ys.iter().copied().collect();
            Ok(proof_states(req, &spent))
        });
        let received = pocket(pdb.clone(), Arc::new(MockMintMeltRepository::new()))
            .check_pending_commitments(1, Arc::new(connector))
            .await
            .unwrap();

        let [(tx, _)] = received.as_slice() else {
            panic!("one receive recovered");
        };
        assert_eq!(tx.fees.swap, Amount::from(2u64));
        assert!(pdb.list_unspent().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn replayed_commitment_does_not_bring_back_spent_proofs() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let mint_keyset = bcr_wallet_core::util::to_keyset(&keyset, None);
        let pdb = in_memory_pdb();
        pdb.store_commitment(expired_commitment(&keyset, true))
            .await
            .unwrap();

        let mut connector = MockClowderMintConnector::new();
        connector
            .expect_get_mint_keyset()
            .returning(move |_| Ok(mint_keyset.clone()));
        connector
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outputs, _| {
                Ok(outputs
                    .iter()
                    .map(|bm| bcr_common::core::signature::sign_ecash(&keyset, bm).unwrap())
                    .collect())
            });
        connector.expect_post_check_state().returning(|req| {
            let spent = req.ys.iter().copied().collect();
            Ok(proof_states(req, &spent))
        });
        pocket(pdb.clone(), Arc::new(MockMintMeltRepository::new()))
            .check_pending_commitments(1, Arc::new(connector))
            .await
            .unwrap();

        assert!(pdb.list_unspent().await.unwrap().is_empty());
        assert!(pdb.list_commitments().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn receive_commitment_resolved_by_protest_is_kept_and_returns_its_transaction() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let mint_keyset = bcr_wallet_core::util::to_keyset(&keyset, None);
        let pdb = in_memory_pdb();
        let mut record = expired_commitment(&keyset, true);
        record.transaction = Some(receive_tx(Amount::from(10u64)));
        pdb.store_commitment(record.clone()).await.unwrap();

        let mut alpha = MockClowderMintConnector::new();
        alpha
            .expect_get_mint_keyset()
            .returning(move |_| Ok(mint_keyset.clone()));
        alpha
            .expect_post_swap_committed()
            .returning(|_, _, _| Err(Error::MintClientBadRequest("unknown".to_string())));
        alpha.expect_post_restore().returning(|_| Ok(vec![]));
        let signatures: Vec<cdk00::BlindSignature> = record
            .outputs
            .iter()
            .map(|bm| bcr_common::core::signature::sign_ecash(&keyset, bm).unwrap())
            .collect();
        let mut beta = MockClowderMintConnector::new();
        beta.expect_post_protest_swap()
            .times(1)
            .returning(move |_| {
                Ok(ProtestOutcome::Resolved(
                    signatures.iter().cloned().map(Into::into).collect(),
                ))
            });
        let pocket = pocket_with_beta(
            pdb.clone(),
            Arc::new(MockMintMeltRepository::new()),
            vec![Arc::new(beta) as Arc<dyn crate::ClowderMintConnector>],
            random_alpha_id(),
        );
        let received = pocket
            .check_pending_commitments(1, Arc::new(alpha))
            .await
            .unwrap();

        let [(tx, commitment)] = received.as_slice() else {
            panic!("one receive recovered");
        };
        assert_eq!(*commitment, record.commitment);
        assert_eq!(tx.fees.swap, Amount::from(2u64));
        assert_eq!(pdb.list_commitments().await.unwrap().len(), 1);
        assert_eq!(pdb.list_unspent().await.unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_receive_proofs_never_reuses_counter_indices() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let k_infos = test_kinfos(info);

        let pdb: Arc<dyn PocketRepository> = Arc::new(
            bcr_wallet_persistence::test_utils::tests::in_memory_pocket_db(
                &bcr_wallet_persistence::test_utils::tests::wallet_id(),
                CurrencyUnit::Sat,
            ),
        );
        let mdb: Arc<dyn MintMeltRepository> = Arc::new(MockMintMeltRepository::new());

        let seen_outputs: Arc<Mutex<Vec<cdk00::BlindedMessage>>> = Arc::new(Mutex::new(Vec::new()));

        let mut connector = MockClowderMintConnector::new();
        let cloned_keyset = keyset.clone();
        connector
            .expect_get_mint_keyset()
            .times(2)
            .with(eq(kid))
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&cloned_keyset, None)));
        let seen_for_commit = seen_outputs.clone();
        connector
            .expect_post_swap_commitment()
            .times(2)
            .returning(move |_, outputs, _, _, _| {
                let mut seen = seen_for_commit.lock().unwrap();
                for output in &outputs {
                    assert!(
                        !seen.contains(output),
                        "blinded message reused across concurrent swaps"
                    );
                }
                seen.extend(outputs);
                Ok(mock_commitment_result())
            });
        let sign_keyset = keyset.clone();
        connector
            .expect_post_swap_committed()
            .times(2)
            .returning(move |_, outp, _| {
                let amounts = outp.iter().map(|b| b.amount).collect::<Vec<_>>();
                Ok(core_tests::generate_ecash_signatures(
                    &sign_keyset,
                    &amounts,
                ))
            });
        let connector: Arc<dyn ClowderMintConnector> = Arc::new(connector);

        let pocket = Arc::new(pocket(pdb, mdb));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let pocket = pocket.clone();
            let connector = connector.clone();
            let k_infos = k_infos.clone();
            let proofs = core_tests::generate_random_ecash_proofs(
                &keyset,
                &[Amount::from(8u64), Amount::from(16u64)],
            );
            handles.push(tokio::spawn(async move {
                pocket
                    .receive_proofs(connector, &k_infos, proofs, test_swap_config())
                    .await
                    .expect("receive_proofs should succeed")
            }));
        }

        for handle in handles {
            handle.await.expect("task should not panic");
        }

        assert_eq!(
            seen_outputs.lock().unwrap().len(),
            4,
            "both concurrent swaps should have minted their outputs"
        );
    }

    #[tokio::test]
    async fn reclaim_proofs_into_pocket() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let k_infos = test_kinfos(info);
        let amounts = [Amount::from(8u64), Amount::from(16u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);

        let ys: Vec<cdk01::PublicKey> = proofs.iter().map(|p| p.y().expect("valid y")).collect();

        let mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();
        let cloned_keyset = keyset.clone();

        connector
            .expect_get_mint_keyset()
            .times(1)
            .with(eq(kid))
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&cloned_keyset, None)));
        let proofs_clone = proofs.clone();
        let ys_clone = ys.clone();
        pdb.expect_load_proofs()
            .times(1)
            .with(eq(ys_clone))
            .returning(move |_| {
                let mut map = HashMap::new();
                map.insert(proofs_clone[0].y().unwrap(), proofs_clone[0].clone());
                map.insert(proofs_clone[1].y().unwrap(), proofs_clone[1].clone());
                Ok(map)
            });
        pdb.expect_reserve_counter()
            .times(1)
            .with(eq(kid), eq(2))
            .returning(|_, _| Ok(0));
        setup_commitment_mocks(&mut connector, &mut pdb);
        connector
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outp, _| {
                let amounts = outp.iter().map(|b| b.amount).collect::<Vec<_>>();
                let signatures = core_tests::generate_ecash_signatures(&keyset, &amounts);
                Ok(signatures)
            });
        pdb.expect_store_new().times(2).returning(|p| {
            let y = p.y().expect("Hash to curve should not fail");
            Ok(y)
        });

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let reclaimed = pocket
            .reclaim_proofs(&ys, &k_infos, Arc::new(connector), test_swap_config())
            .await
            .expect("reclaim works");
        assert_eq!(reclaimed, Amount::from(24u64));
    }

    #[tokio::test]
    async fn recover_pending_stale_proofs_into_pocket() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let k_infos = test_kinfos(info);
        let amounts = [Amount::from(8u64), Amount::from(16u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);

        // we pretend that the second proof belongs to a pending transaction we don't want to recover
        let pending_tx_y = proofs[1].clone().y().unwrap();

        let mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();
        let cloned_keyset = keyset.clone();

        connector
            .expect_get_mint_keyset()
            .times(1)
            .with(eq(kid))
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&cloned_keyset, None)));
        connector
            .expect_post_check_state()
            .times(1)
            .returning(move |request| {
                let states = request
                    .ys
                    .iter()
                    .map(|y| cdk07::ProofState {
                        y: *y,
                        state: cdk07::State::Unspent,
                        witness: None,
                    })
                    .collect();
                Ok(states)
            });
        let proofs_clone = proofs.clone();
        pdb.expect_list_pending().times(1).returning(move || {
            let mut map = HashMap::new();
            map.insert(proofs_clone[0].y().unwrap(), proofs_clone[0].clone());
            map.insert(proofs_clone[1].y().unwrap(), proofs_clone[1].clone());
            Ok(map)
        });
        pdb.expect_reserve_counter()
            .times(1)
            .with(eq(kid), eq(1))
            .returning(|_, _| Ok(0));
        let proofs_clone_mark = proofs.clone();
        pdb.expect_mark_pending_as_spent()
            .times(1)
            .returning(move |_| Ok(proofs_clone_mark[0].clone()));
        setup_commitment_mocks(&mut connector, &mut pdb);
        connector
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outp, _| {
                let amounts = outp.iter().map(|b| b.amount).collect::<Vec<_>>();
                let signatures = core_tests::generate_ecash_signatures(&keyset, &amounts);
                Ok(signatures)
            });
        pdb.expect_store_new().times(1).returning(|p| {
            let y = p.y().expect("Hash to curve should not fail");
            Ok(y)
        });

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let recovered = pocket
            .recover_pending_stale_proofs(
                &[pending_tx_y],
                &k_infos,
                Arc::new(connector),
                test_swap_config(),
            )
            .await
            .expect("recover pending stale proofs works");
        assert_eq!(recovered, Amount::from(8u64));
    }

    fn sample_exchange_record(locktime: u64) -> ExchangeRecord {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        ExchangeRecord {
            hash_lock: Sha256::hash(&cashu::SecretKey::generate().to_secret_bytes()),
            refund_secret: *cashu::SecretKey::generate(),
            alpha_inputs: vec![],
            premints: HashMap::new(),
            alpha_url: url::Url::parse("https://alpha.example.com").unwrap(),
            alpha_clowder_id: *cashu::SecretKey::generate().public_key(),
            locktime,
            locked_proofs: Some(core_tests::generate_random_ecash_proofs(
                &keyset,
                &[Amount::from(16u64)],
            )),
        }
    }

    fn no_clients() -> Box<ClientFactory> {
        Box::new(|url| panic!("refund contacted {url}"))
    }

    #[tokio::test]
    async fn refund_expired_exchanges_refunds_locked_proofs_after_locktime() {
        let record = sample_exchange_record(1_000);
        let hash_lock = record.hash_lock;
        let clowder_id = record.alpha_clowder_id;
        let reason = ForeignMintProofReason::ExchangeRefund {
            alpha_url: record.alpha_url.clone(),
        };

        let mut pdb = MockPocketRepository::new();
        pdb.expect_list_exchange_records()
            .times(2)
            .returning(move || Ok(vec![record.clone()]));
        pdb.expect_list_commitments()
            .times(1)
            .returning(|| Ok(vec![]));
        pdb.expect_store_foreign_mint_proof()
            .times(1)
            .withf(move |fmp| {
                fmp.clowder_id == clowder_id
                    && fmp.reason == reason
                    && matches!(&fmp.proof.witness, Some(cashu::Witness::HTLCWitness(w)) if w.preimage.is_empty())
            })
            .returning(|fmp| Ok(fmp.proof.y().unwrap()));
        pdb.expect_delete_exchange_record()
            .times(1)
            .with(eq(hash_lock))
            .returning(|_| Ok(()));
        let pocket = pocket(Arc::new(pdb), Arc::new(MockMintMeltRepository::new()));

        // NUT-14 opens the refund path only once locktime < now
        let refunded = pocket
            .refund_expired_exchanges(1_000, no_clients().as_ref())
            .await
            .unwrap();
        assert_eq!(refunded, 0);
        let refunded = pocket
            .refund_expired_exchanges(1_001, no_clients().as_ref())
            .await
            .unwrap();
        assert_eq!(refunded, 1);
    }

    #[tokio::test]
    async fn lock_exchange_keeps_commitment_when_locked_proofs_fail_to_store() {
        let (info, mint_keyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mint_keyset, None);
        let premint = cdk00::PreMintSecrets::random(
            info.id.into(),
            Amount::from(10u64),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&keyset),
        )
        .unwrap();
        let mut record = sample_exchange_record(u64::MAX);
        record.locked_proofs = None;
        record.alpha_inputs = core_tests::generate_random_ecash_proofs(
            &mint_keyset,
            &[Amount::from(8u64), Amount::from(2u64)],
        );
        record.premints = HashMap::from([(info.id, premint)]);

        let mut pdb = MockPocketRepository::new();
        let mut stores = 0;
        pdb.expect_store_exchange_record()
            .times(2)
            .returning(move |record| {
                stores += 1;
                if stores == 1 {
                    assert!(record.locked_proofs.is_none());
                    Ok(())
                } else {
                    assert!(record.locked_proofs.is_some());
                    Err(bcr_wallet_persistence::error::Error::BorshSerialization(
                        "simulated store failure".to_string(),
                    ))
                }
            });
        pdb.expect_mark_reservations_sent().returning(|_| Ok(()));
        pdb.expect_clear_reservations().returning(|_| Ok(()));
        pdb.expect_store_commitment().times(1).returning(|_| Ok(()));
        pdb.expect_delete_commitment().times(0);
        let pocket = pocket(Arc::new(pdb), Arc::new(MockMintMeltRepository::new()));

        let mut alpha = MockClowderMintConnector::new();
        alpha
            .expect_post_swap_commitment()
            .times(1)
            .returning(|inputs, outputs, _, _, _| {
                Ok(crate::external::mint::SwapCommitmentResult {
                    inputs_ys: inputs.iter().map(|p| p.y().unwrap()).collect(),
                    outputs,
                    ..mock_commitment_result()
                })
            });
        alpha
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outputs, _| {
                let amounts: Vec<Amount> = outputs.iter().map(|b| b.amount).collect();
                Ok(core_tests::generate_ecash_signatures(
                    &mint_keyset,
                    &amounts,
                ))
            });
        let mut alpha_beta = crate::pocket::MockBetaProvider::new();
        alpha_beta
            .expect_attest()
            .returning(|_| Ok(crate::pocket::test_utils::tests::mock_attestation()));

        let res = pocket
            .lock_exchange(
                record,
                HashMap::from([(info.id, keyset)]),
                Arc::new(alpha),
                test_swap_config(),
                Arc::new(alpha_beta),
            )
            .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn pay_onchain_melt() {
        let quote_id = Uuid::new_v4();
        let rid = Uuid::new_v4();
        let tx_id = bitcoin::Txid::from_str(
            "c66bdb3be47c2252cf60bf98da828c595592b91637e4bab88471a7eb76e81562",
        )
        .unwrap();

        let mut mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();

        let ephemeral = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let commitment_sig = cashu::SecretKey::generate().sign(&[0u8; 32]).unwrap();
        let wallet_key = cashu::PublicKey::from(secp256k1::PublicKey::from_keypair(&ephemeral));
        let body = wire_melt::MeltQuoteOnchainResponseBody {
            quote: quote_id,
            inputs: bcr_common::wire::attestation::AttestedFingerprints {
                inputs: vec![],
                attestation: crate::pocket::test_utils::tests::mock_attestation(),
            },
            address: bitcoin::Address::from_str("tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0")
                .expect("valid address"),
            amount: bitcoin::Amount::from_sat(100),
            network_fee: bitcoin::Amount::from_sat(10),
            melt_fee: bitcoin::Amount::from_sat(1),
            credit_fee: bitcoin::Amount::ZERO,
            expiry: 999999,
            wallet_key: *wallet_key,
        };
        use bitcoin::base64::{Engine, engine::general_purpose::STANDARD};
        let body_content = STANDARD.encode(borsh::to_vec(&body).unwrap());
        let commitment = MeltCommitmentRecord {
            quote_id,
            expiry: 999999,
            commitment: commitment_sig,
            ephemeral_secret: secp256k1::SecretKey::from_keypair(&ephemeral),
            body_content,
        };
        let mut seq = mockall::Sequence::new();
        mdb.expect_store_melt_commitment()
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(()));

        pdb.expect_load_proofs()
            .times(1)
            .returning(|_| Ok(HashMap::new()));

        connector
            .expect_post_melt_onchain()
            .times(1)
            .in_sequence(&mut seq)
            .returning(move |_| Ok(wire_melt::MeltOnchainResponse { txid: tx_id }));

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let melt_ref = MeltReference {
            rid,
            commitment,
            reservation: Default::default(),
        };
        pocket.prepared_melts.insert(rid, melt_ref);

        let res = pocket
            .pay_onchain_melt(rid, Arc::new(connector))
            .await
            .expect("pay melt works");
        assert_eq!(res.0, tx_id);
    }

    fn mock_melt_commitment_body(quote_id: Uuid, amount: u64) -> String {
        mock_melt_commitment_body_with_inputs(quote_id, amount, vec![])
    }

    fn mock_melt_commitment_body_with_inputs(
        quote_id: Uuid,
        amount: u64,
        inputs: Vec<bcr_common::wire::keys::ProofFingerprint>,
    ) -> String {
        let ephemeral = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let wallet_key = cashu::PublicKey::from(secp256k1::PublicKey::from_keypair(&ephemeral));
        let body = wire_melt::MeltQuoteOnchainResponseBody {
            quote: quote_id,
            inputs: bcr_common::wire::attestation::AttestedFingerprints {
                inputs,
                attestation: crate::pocket::test_utils::tests::mock_attestation(),
            },
            address: bitcoin::Address::from_str("tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0")
                .expect("valid address"),
            amount: bitcoin::Amount::from_sat(amount),
            network_fee: bitcoin::Amount::from_sat(3),
            melt_fee: bitcoin::Amount::from_sat(1),
            credit_fee: bitcoin::Amount::ZERO,
            expiry: 999999,
            wallet_key: *wallet_key,
        };
        use bitcoin::base64::{Engine, engine::general_purpose::STANDARD};
        STANDARD.encode(borsh::to_vec(&body).unwrap())
    }

    fn unresponsive_mint() -> crate::external::mint::HttpClientExt {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = url::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                held.push(stream);
            }
        });
        crate::external::mint::HttpClientExt::new(
            url,
            crate::external::mint::MintTimeouts {
                connect: std::time::Duration::from_secs(1),
                request: std::time::Duration::from_millis(200),
            },
        )
    }

    async fn prepared_melt(
        pdb: Arc<bcr_wallet_persistence::redb::pocket::PocketDB>,
        mdb: MockMintMeltRepository,
        k_infos: &HashMap<ecash::Id, KeySetInfo>,
        proofs: Vec<cdk00::Proof>,
        expiry: u64,
    ) -> (super::Pocket, MeltSummary) {
        for proof in proofs {
            pdb.store_new(proof).await.unwrap();
        }
        let quote_id = Uuid::new_v4();
        let mut connector = MockClowderMintConnector::new();
        connector
            .expect_post_melt_quote_onchain()
            .times(1)
            .returning(move |inputs, amount, _, _, _, _, _, _| {
                let fingerprints = inputs
                    .into_iter()
                    .map(|p| bcr_common::wire::keys::ProofFingerprint::try_from(p).unwrap())
                    .collect();
                Ok(MeltQuoteResult {
                    quote_id,
                    expiry,
                    commitment: cashu::SecretKey::generate().sign(&[0; 32]).unwrap(),
                    ephemeral_secret: secp256k1::SecretKey::from_keypair(
                        &secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng()),
                    ),
                    body_content: mock_melt_commitment_body_with_inputs(
                        quote_id,
                        amount.to_sat(),
                        fingerprints,
                    ),
                })
            });

        let pocket = pocket(pdb, Arc::new(mdb));
        let summary = pocket
            .prepare_onchain_melt(
                valid_payment_address_testnet().assume_checked().to_string(),
                24,
                3,
                1,
                0,
                k_infos,
                Arc::new(connector),
                test_swap_config(),
            )
            .await
            .expect("prepare melt works");
        (pocket, summary)
    }

    #[tokio::test]
    async fn an_unpaid_melt_is_not_stored_and_holds_its_proofs_until_its_quote_expires() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        for (expiry, freed) in [(u64::MAX, 0), (0, 3)] {
            let proofs = core_tests::generate_random_ecash_proofs(
                &keyset,
                &[Amount::from(4), Amount::from(8), Amount::from(16)],
            );
            let mdb = MockMintMeltRepository::new();
            let (pocket, summary) =
                prepared_melt(in_memory_pdb(), mdb, &k_infos, proofs, expiry).await;

            let mut connector = MockClowderMintConnector::new();
            connector
                .expect_post_check_state()
                .times(1)
                .withf(move |req| req.ys.len() == freed)
                .returning(|_| Ok(vec![]));
            pocket
                .recover_pending_stale_proofs(
                    &[],
                    &k_infos,
                    Arc::new(connector),
                    test_swap_config(),
                )
                .await
                .unwrap();
            let payable = pocket.prepared_melts.take(summary.request_id).is_some();
            assert_eq!(payable, freed == 0);
        }
    }

    async fn melt_timed_out(
        pdb: Arc<bcr_wallet_persistence::redb::pocket::PocketDB>,
        k_infos: &HashMap<ecash::Id, KeySetInfo>,
        proofs: Vec<cdk00::Proof>,
    ) -> super::Pocket {
        let mut mdb = MockMintMeltRepository::new();
        mdb.expect_store_melt_commitment()
            .times(1)
            .returning(|_| Ok(()));
        let (pocket, summary) = prepared_melt(pdb, mdb, k_infos, proofs, 999999).await;
        let Err(err) = pocket
            .pay_onchain_melt(summary.request_id, Arc::new(unresponsive_mint()))
            .await
        else {
            panic!("the melt request must time out");
        };
        assert!(matches!(err, Error::ReqwestClient(ref e) if e.is_timeout()));
        pocket
    }

    #[tokio::test]
    async fn melt_timeout_reconciles_via_check_state() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[Amount::from(4), Amount::from(8), Amount::from(16)],
        );
        let inputs: HashSet<_> = proofs.iter().map(|p| p.y().unwrap()).collect();
        let pdb = in_memory_pdb();
        let pocket = melt_timed_out(pdb.clone(), &k_infos, proofs).await;

        let pending: HashSet<_> = pdb.list_pending().await.unwrap().into_keys().collect();
        assert_eq!(pending, inputs);
        assert!(pdb.list_unspent().await.unwrap().is_empty());

        let spent_at_mint = inputs.clone();
        let mut connector = MockClowderMintConnector::new();
        connector
            .expect_post_check_state()
            .times(1)
            .returning(move |req| Ok(proof_states(req, &spent_at_mint)));
        let recovered = pocket
            .recover_pending_stale_proofs(&[], &k_infos, Arc::new(connector), test_swap_config())
            .await
            .expect("recover works");

        assert_eq!(recovered, Amount::ZERO);
        assert!(pdb.list_pending().await.unwrap().is_empty());
        assert!(pdb.list_unspent().await.unwrap().is_empty());
        let spent: HashSet<_> = pdb.list_spent().await.unwrap().into_keys().collect();
        assert_eq!(spent, inputs);
    }

    #[tokio::test]
    async fn protest_melt_resolved() {
        let quote_id = Uuid::new_v4();
        let tx_id = bitcoin::Txid::from_str(
            "c66bdb3be47c2252cf60bf98da828c595592b91637e4bab88471a7eb76e81562",
        )
        .unwrap();

        let mut mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        pdb.expect_load_proofs().returning(|_| Ok(HashMap::new()));

        let ephemeral = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let commitment_sig = cashu::SecretKey::generate().sign(&[0u8; 32]).unwrap();
        let body_content = mock_melt_commitment_body(quote_id, 100);
        mdb.expect_load_melt_commitment()
            .times(1)
            .returning(move |_| {
                Ok(bcr_wallet_persistence::MeltCommitmentRecord {
                    quote_id,
                    expiry: 999999,
                    commitment: commitment_sig,
                    ephemeral_secret: secp256k1::SecretKey::from_keypair(&ephemeral),
                    body_content: body_content.clone(),
                })
            });

        mdb.expect_delete_melt_commitment()
            .times(1)
            .returning(|_| Ok(()));

        let mut beta_mock = MockClowderMintConnector::new();
        beta_mock
            .expect_post_protest_melt()
            .times(1)
            .returning(move |_| Ok(ProtestOutcome::Resolved(tx_id)));
        let alpha_id = bitcoin::secp256k1::PublicKey::from_keypair(
            &bitcoin::secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng()),
        );
        let pocket = pocket_with_beta(
            Arc::new(pdb),
            Arc::new(mdb),
            vec![Arc::new(beta_mock) as Arc<dyn crate::ClowderMintConnector>],
            alpha_id,
        );
        let result = pocket
            .protest_melt(quote_id)
            .await
            .expect("protest_melt resolved works");

        assert!(matches!(
            result.base.status,
            wire_common::ProtestStatus::Resolved
        ));
        assert_eq!(result.txid, Some(tx_id));
        assert_eq!(result.fees.network, Amount::from(3u64));
        assert_eq!(result.fees.melt, Amount::from(1u64));
        assert!(result.base.result.is_some());
    }

    #[tokio::test]
    async fn protest_melt_rabid() {
        let quote_id = Uuid::new_v4();

        let mut mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        pdb.expect_load_proofs().returning(|_| {
            Err(bcr_wallet_persistence::error::Error::ProofNotFound(
                cashu::SecretKey::generate().public_key(),
            ))
        });

        let ephemeral = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let commitment_sig = cashu::SecretKey::generate().sign(&[0u8; 32]).unwrap();
        let body_content = mock_melt_commitment_body(quote_id, 100);
        mdb.expect_load_melt_commitment()
            .times(1)
            .returning(move |_| {
                Ok(bcr_wallet_persistence::MeltCommitmentRecord {
                    quote_id,
                    expiry: 999999,
                    commitment: commitment_sig,
                    ephemeral_secret: secp256k1::SecretKey::from_keypair(&ephemeral),
                    body_content: body_content.clone(),
                })
            });

        let mut beta_mock = MockClowderMintConnector::new();
        beta_mock
            .expect_post_protest_melt()
            .times(1)
            .withf(|req| req.inputs.is_none())
            .returning(|_| Ok(ProtestOutcome::Rabid));
        let alpha_id = bitcoin::secp256k1::PublicKey::from_keypair(
            &bitcoin::secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng()),
        );
        let pocket = pocket_with_beta(
            Arc::new(pdb),
            Arc::new(mdb),
            vec![Arc::new(beta_mock) as Arc<dyn crate::ClowderMintConnector>],
            alpha_id,
        );
        let result = pocket
            .protest_melt(quote_id)
            .await
            .expect("protest_melt rabid works");

        assert!(matches!(
            result.base.status,
            wire_common::ProtestStatus::Rabid
        ));
        assert!(result.txid.is_none());
        assert!(result.base.result.is_none());
    }

    fn melt_record(
        quote_id: Uuid,
        body_content: String,
    ) -> bcr_wallet_persistence::MeltCommitmentRecord {
        let ephemeral = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        bcr_wallet_persistence::MeltCommitmentRecord {
            quote_id,
            expiry: 999999,
            commitment: cashu::SecretKey::generate().sign(&[0u8; 32]).unwrap(),
            ephemeral_secret: secp256k1::SecretKey::from_keypair(&ephemeral),
            body_content,
        }
    }

    async fn stored_states(
        pdb: &dyn PocketRepository,
        ys: &[cdk01::PublicKey],
    ) -> Vec<cdk07::State> {
        let mut states = Vec::with_capacity(ys.len());
        for y in ys {
            states.push(pdb.load_proof(*y).await.unwrap().1);
        }
        states
    }

    async fn spend(pdb: &dyn PocketRepository, ys: &[cdk01::PublicKey]) {
        pdb.mark_as_pendingspent(ys.to_vec()).await.unwrap();
        for y in ys {
            pdb.mark_pending_as_spent(*y).await.unwrap();
        }
    }

    #[tokio::test]
    async fn protest_rabid_releases_melt_inputs() {
        let quote_id = Uuid::new_v4();
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[Amount::from(16u64), Amount::from(8u64)],
        );
        let fingerprints: Vec<_> = proofs
            .iter()
            .cloned()
            .map(|p| bcr_common::wire::keys::ProofFingerprint::try_from(p).unwrap())
            .collect();
        let ys: Vec<cashu::PublicKey> = proofs.iter().map(|p| p.y().unwrap()).collect();
        let mut sent_secrets: Vec<String> = proofs.iter().map(|p| p.secret.to_string()).collect();
        sent_secrets.sort();
        let pdb = in_memory_pdb();
        for proof in proofs {
            pdb.store_pendingspent(proof).await.unwrap();
        }

        let mut mdb = MockMintMeltRepository::new();
        let record = melt_record(
            quote_id,
            mock_melt_commitment_body_with_inputs(quote_id, 100, fingerprints),
        );
        mdb.expect_load_melt_commitment()
            .times(2)
            .returning(move |_| Ok(record.clone()));
        mdb.expect_delete_melt_commitment().never();
        let mut beta = MockClowderMintConnector::new();
        beta.expect_post_protest_melt()
            .times(2)
            .withf(move |req| {
                let sent = req.inputs.as_ref().expect("inputs are sent");
                let mut secrets: Vec<String> = sent.iter().map(|p| p.secret.to_string()).collect();
                secrets.sort();
                secrets == sent_secrets && sent.iter().all(|p| p.dleq.is_none())
            })
            .returning(|_| Ok(ProtestOutcome::Rabid));
        let pocket = pocket_with_beta(
            pdb.clone(),
            Arc::new(mdb),
            vec![Arc::new(beta) as Arc<dyn crate::ClowderMintConnector>],
            random_alpha_id(),
        );

        let result = pocket.protest_melt(quote_id).await.unwrap();
        assert_eq!(result.base.status, wire_common::ProtestStatus::Rabid);
        assert_eq!(
            stored_states(pdb.as_ref(), &ys).await,
            vec![cdk07::State::Unspent; 2]
        );

        spend(pdb.as_ref(), &ys).await;
        let result = pocket.protest_melt(quote_id).await.unwrap();
        assert_eq!(result.base.status, wire_common::ProtestStatus::Rabid);
        assert_eq!(
            stored_states(pdb.as_ref(), &ys).await,
            vec![cdk07::State::Spent; 2]
        );
    }

    #[tokio::test]
    async fn protest_all_betas_failing_keeps_commitment() {
        let quote_id = Uuid::new_v4();
        let mut mdb = MockMintMeltRepository::new();
        let record = melt_record(quote_id, mock_melt_commitment_body(quote_id, 100));
        mdb.expect_load_melt_commitment()
            .returning(move |_| Ok(record.clone()));
        mdb.expect_delete_melt_commitment().never();
        let mut pdb = MockPocketRepository::new();
        pdb.expect_load_proofs().returning(|_| Ok(HashMap::new()));

        let betas: Vec<Arc<dyn crate::ClowderMintConnector>> = (0..3)
            .map(|_| {
                let mut beta = MockClowderMintConnector::new();
                beta.expect_post_protest_melt().times(1).returning(|_| {
                    Err(Error::MintClientServiceUnavailable("beta down".to_string()))
                });
                Arc::new(beta) as Arc<dyn crate::ClowderMintConnector>
            })
            .collect();
        let pocket = pocket_with_beta(Arc::new(pdb), Arc::new(mdb), betas, random_alpha_id());

        let result = pocket.protest_melt(quote_id).await;
        assert!(
            matches!(result, Err(Error::MintClientServiceUnavailable(_))),
            "{result:?}"
        );
    }

    async fn mint_onchain_at(names_amount: bool, commits: bool) -> Result<MintSummary> {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let (info_2, _) = core_tests::generate_random_ecash_keyset();
        let kid = std::cmp::min(info.id, info_2.id);
        let mut k_infos = test_kinfos(info);
        k_infos.extend(test_kinfos(info_2));
        let amount = bitcoin::Amount::from_sat(24);

        let mut mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();

        pdb.expect_reserve_counter()
            .times(1)
            .with(eq(kid), always())
            .returning(|_, _| Ok(0));
        pdb.expect_mark_reservations_sent()
            .times(1)
            .returning(|_| Ok(()));
        pdb.expect_clear_reservations()
            .times(1)
            .returning(|_| Ok(()));

        let denominations = keyset.keys.keys().len();
        mdb.expect_store_mint()
            .withf(move |_, stored, _, _, premint, _, _, _| {
                *stored == amount && premint.len() == denominations
            })
            .times(usize::from(!names_amount || commits))
            .returning(|_, _, _, _, _, _, _, _| Ok(Uuid::new_v4()));

        let clowder_keypair = {
            let secret_bytes: [u8; 32] = rand::random();
            bitcoin::secp256k1::Keypair::from_seckey_slice(
                bitcoin::secp256k1::SECP256K1,
                &secret_bytes,
            )
            .unwrap()
        };
        let clowder_id = bitcoin::secp256k1::PublicKey::from_keypair(&clowder_keypair);

        connector
            .expect_post_mint_quote_onchain()
            .times(if names_amount { 1 } else { 2 })
            .returning(move |req| {
                let blinded = req.blinded_messages.iter().map(|b| u64::from(b.amount));
                let body = wire_mint::OnchainMintQuoteResponseBodyV1 {
                    quote: if commits {
                        quote_id(&req.wallet_key)
                    } else {
                        Uuid::new_v4()
                    },
                    address: "tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0".to_string(),
                    payment_amount: req
                        .amount
                        .filter(|_| names_amount)
                        .unwrap_or(bitcoin::Amount::from_sat(blinded.sum())),
                    expiry: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                    blinded_messages: req.blinded_messages,
                    wallet_key: req.wallet_key,
                };
                let (content, commitment) =
                    bcr_common::core::signature::serialize_n_schnorr_sign_borsh_msg(
                        &body,
                        &clowder_keypair,
                    )
                    .unwrap();
                Ok(wire_mint::OnchainMintQuoteResponse {
                    content,
                    commitment,
                })
            });

        let keyset_clone = keyset.clone();
        connector
            .expect_get_mint_keyset()
            .times(1)
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&keyset_clone, None)));

        let mut beta_mock = MockClowderMintConnector::new();
        setup_attestation_mock(&mut beta_mock);
        let pocket = pocket_with_beta(
            Arc::new(pdb),
            Arc::new(mdb),
            vec![Arc::new(beta_mock) as Arc<dyn crate::ClowderMintConnector>],
            clowder_id,
        );

        let summary = pocket
            .mint_onchain(amount, &k_infos, Arc::new(connector))
            .await?;
        assert_eq!(summary.amount, amount);
        Ok(summary)
    }

    fn mint_quote_pocket(
        pdb: Arc<dyn PocketRepository>,
        clowder_id: bitcoin::secp256k1::PublicKey,
    ) -> super::Pocket {
        let mut mdb = MockMintMeltRepository::new();
        mdb.expect_store_mint()
            .returning(|_, _, _, _, _, _, _, _| Ok(Uuid::new_v4()));
        let mut beta_mock = MockClowderMintConnector::new();
        setup_attestation_mock(&mut beta_mock);
        pocket_with_beta(
            pdb,
            Arc::new(mdb),
            vec![Arc::new(beta_mock) as Arc<dyn crate::ClowderMintConnector>],
            clowder_id,
        )
    }

    #[tokio::test]
    async fn mint_onchain_releases_counters_only_when_the_quote_is_refused() {
        use bcr_common::{
            client::mint::{BRError, Error as MintError},
            wire::clowder::ClowderRejection,
        };
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let k_infos = test_kinfos(info);
        let amount = bitcoin::Amount::from_sat(24);
        let failures = [
            (
                Error::MintClientServiceUnavailable("operation timed out".into()),
                keyset.keys.len() as u32,
            ),
            (
                Error::Mint(MintError::InvalidRequest(BRError::Clowder(
                    serde_json::to_value(ClowderRejection::OutputsReserved).unwrap(),
                ))),
                0,
            ),
        ];
        for (failure, tip) in failures {
            let mut connector = MockClowderMintConnector::new();
            let mint_keyset = bcr_wallet_core::util::to_keyset(&keyset, None);
            connector
                .expect_get_mint_keyset()
                .returning(move |_| Ok(mint_keyset.clone()));
            let mut failure = Some(failure);
            connector
                .expect_post_mint_quote_onchain()
                .returning(move |_| Err(failure.take().unwrap()));
            let pdb = in_memory_pdb();
            mint_quote_pocket(pdb.clone(), random_alpha_id())
                .mint_onchain(amount, &k_infos, Arc::new(connector))
                .await
                .expect_err("quote fails");
            assert_eq!(pdb.reserve_counter(kid, 0).await.unwrap(), tip);
            drop(pdb);
        }
    }

    #[tokio::test]
    async fn mint_onchain() {
        mint_onchain_at(true, true)
            .await
            .expect("mint onchain works");
    }

    #[tokio::test]
    async fn mint_onchain_at_a_mint_that_ignores_the_named_amount() {
        mint_onchain_at(false, false)
            .await
            .expect("mint onchain works");
    }

    #[tokio::test]
    async fn mint_onchain_refuses_a_quote_id_that_does_not_commit_to_the_wallet_key() {
        mint_onchain_at(true, false).await.unwrap_err();
    }

    #[tokio::test]
    async fn check_pending_mints() {
        let uuid = Uuid::new_v4();
        let amount = bitcoin::Amount::from_sat(24);
        let (_, keyset) = core_tests::generate_random_ecash_keyset();

        let mut mdb = MockMintMeltRepository::new();
        let pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();

        mdb.expect_list_mints()
            .times(1)
            .returning(move || Ok(vec![uuid]));

        let keyset_clone = keyset.clone();
        let dummy_secret = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
        mdb.expect_load_mint().times(1).returning(move |_| {
            let premint = cdk00::PreMintSecrets::random(
                bcr_wallet_core::util::to_keyset(&keyset_clone, None)
                    .id
                    .into(),
                Amount::from(amount.to_sat()),
                &SplitTarget::None,
                &bcr_wallet_core::util::to_fee_and_amounts(&bcr_wallet_core::util::to_keyset(
                    &keyset_clone,
                    None,
                )),
            )
            .unwrap();
            let dummy_sig = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64])
                .expect("valid sig bytes");
            Ok(bcr_wallet_persistence::MintRecord {
                summary: MintSummary {
                    quote_id: uuid,
                    amount,
                    address: bitcoin::Address::from_str(
                        "tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0",
                    )
                    .unwrap(),
                    expiry: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                },
                premint,
                content: "dGVzdA==".to_string(),
                commitment: dummy_sig,
                ephemeral_secret: dummy_secret,
            })
        });

        let keyset_clone = keyset.clone();
        connector
            .expect_get_mint_keyset()
            .times(1)
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&keyset_clone, None)));

        connector
            .expect_post_mint_onchain()
            .times(1)
            .returning(move |_| Ok(OnchainMintResponse { signatures: vec![] }));

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));

        let res = pocket
            .check_pending_mints(Arc::new(connector))
            .await
            .expect("check pending mint works");
        assert_eq!(res.len(), 0);
    }

    #[tokio::test]
    async fn check_pending_mints_mints_the_blinds_the_signed_amount_covers() {
        let uuid = Uuid::new_v4();
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let premint = cdk00::PreMintSecrets::random(
            keyset.id.into(),
            Amount::from(15),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&keyset),
        )
        .unwrap();
        let signatures: Vec<cdk00::BlindSignature> = premint
            .blinded_messages()
            .iter()
            .filter(|bm| [2, 8].contains(&u64::from(bm.amount)))
            .map(|bm| bcr_common::core::signature::sign_ecash(&mintkeyset, bm).unwrap())
            .collect();

        let mut mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();
        mdb.expect_list_mints().returning(move || Ok(vec![uuid]));
        mdb.expect_load_mint().returning(move |_| {
            Ok(bcr_wallet_persistence::MintRecord {
                summary: MintSummary {
                    quote_id: uuid,
                    amount: bitcoin::Amount::from_sat(5),
                    address: bitcoin::Address::from_str(
                        "tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0",
                    )
                    .unwrap(),
                    expiry: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                },
                premint: premint.clone(),
                content: "dGVzdA==".to_string(),
                commitment: bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64])
                    .unwrap(),
                ephemeral_secret: secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap(),
            })
        });
        connector
            .expect_get_mint_keyset()
            .returning(move |_| Ok(keyset.clone()));
        connector.expect_post_mint_onchain().returning(move |_| {
            Ok(OnchainMintResponse {
                signatures: signatures.clone(),
            })
        });
        pdb.expect_store_new()
            .times(2)
            .returning(|p| Ok(p.y().unwrap()));
        mdb.expect_store_mint()
            .withf(|_, _, _, _, premint, _, _, _| premint.is_empty())
            .times(1)
            .returning(|qid, _, _, _, _, _, _, _| Ok(qid));

        let res = pocket(Arc::new(pdb), Arc::new(mdb))
            .check_pending_mints(Arc::new(connector))
            .await
            .unwrap();
        assert_eq!(res[&uuid].amount, Amount::from(10));
        assert_eq!(res[&uuid].fee, Amount::ZERO);
    }

    fn minted_record(
        quote_id: Uuid,
        kid: ecash::Id,
        ephemeral_secret: secp256k1::SecretKey,
    ) -> bcr_wallet_persistence::MintRecord {
        bcr_wallet_persistence::MintRecord {
            summary: MintSummary {
                quote_id,
                amount: bitcoin::Amount::from_sat(5),
                address: bitcoin::Address::from_str("tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0")
                    .unwrap(),
                expiry: 0,
            },
            premint: cdk00::PreMintSecrets::new(kid.into()),
            content: "dGVzdA==".to_string(),
            commitment: bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64]).unwrap(),
            ephemeral_secret,
        }
    }

    #[tokio::test]
    async fn check_pending_mints_leaves_a_minted_quote_alone() {
        let uuid = Uuid::new_v4();
        let (info, _) = core_tests::generate_random_ecash_keyset();
        let secret = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
        let mut mdb = MockMintMeltRepository::new();
        mdb.expect_list_mints().returning(move || Ok(vec![uuid]));
        mdb.expect_load_mint()
            .returning(move |_| Ok(minted_record(uuid, info.id, secret)));

        let pocket = pocket(Arc::new(MockPocketRepository::new()), Arc::new(mdb));
        let res = pocket
            .check_pending_mints(Arc::new(MockClowderMintConnector::new()))
            .await
            .unwrap();
        assert!(res.is_empty());
        let quotes = pocket.mint_quotes().await.unwrap();
        assert!(quotes[0].minted);
        assert_eq!(quotes[0].summary.quote_id, uuid);
    }

    #[tokio::test]
    async fn reclaim_mint_is_signed_with_the_quote_key_and_mints_what_the_mint_signs() {
        let (info, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let k_infos = test_kinfos(info);
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let secret = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
        let wallet_key = secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, &secret);
        let uuid = quote_id(&wallet_key);

        let mut mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();
        mdb.expect_load_mint()
            .returning(move |_| Ok(minted_record(uuid, kid, secret)));
        connector
            .expect_get_mint_keyset()
            .returning(move |_| Ok(keyset.clone()));
        pdb.expect_reserve_counter()
            .times(1)
            .returning(|_, _| Ok(0));
        mdb.expect_load_reclaim().returning(|_| Ok(None));
        let mut seq = mockall::Sequence::new();
        pdb.expect_mark_reservations_sent()
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Ok(()));
        mdb.expect_store_reclaim()
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_, _| Ok(()));
        mdb.expect_delete_reclaim().times(1).returning(|_| Ok(()));
        pdb.expect_clear_reservations()
            .times(1)
            .returning(|_| Ok(()));
        connector
            .expect_post_mint_onchain_reclaim()
            .withf(move |req| req.quote == uuid && req.verify_signature(&wallet_key))
            .times(1)
            .returning(move |req| {
                let signatures = req
                    .outputs
                    .iter()
                    .filter(|bm| [2, 8].contains(&u64::from(bm.amount)))
                    .map(|bm| bcr_common::core::signature::sign_ecash(&mintkeyset, bm).unwrap())
                    .collect();
                Ok(OnchainMintResponse { signatures })
            });
        pdb.expect_store_new()
            .times(2)
            .returning(|p| Ok(p.y().unwrap()));

        let res = pocket(Arc::new(pdb), Arc::new(mdb))
            .reclaim_mint(uuid, &k_infos, Arc::new(connector))
            .await
            .unwrap();
        assert_eq!(res.amount, Amount::from(10));
    }

    #[tokio::test]
    async fn pending_mints_restore_an_unanswered_reclaim() {
        let (info, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let secret = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
        let uuid = quote_id(&secp256k1::PublicKey::from_secret_key(
            secp256k1::SECP256K1,
            &secret,
        ));
        let premint = cdk00::PreMintSecrets::random(
            kid.into(),
            Amount::from(15u64),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&keyset),
        )
        .unwrap();

        let mut mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();
        mdb.expect_load_mint()
            .returning(move |_| Ok(minted_record(uuid, kid, secret)));
        let answered = Uuid::new_v4();
        mdb.expect_list_mints()
            .returning(move || Ok(vec![answered, uuid]));
        mdb.expect_load_reclaim()
            .returning(move |qid| Ok((qid == uuid).then(|| premint.clone())));
        mdb.expect_delete_reclaim().times(1).returning(|_| Ok(()));
        connector
            .expect_get_mint_keyset()
            .returning(move |_| Ok(keyset.clone()));
        connector
            .expect_post_restore()
            .times(1)
            .returning(move |req| {
                Ok(req
                    .outputs
                    .into_iter()
                    .filter(|bm| [2, 8].contains(&u64::from(bm.amount)))
                    .map(|bm| {
                        let signature =
                            bcr_common::core::signature::sign_ecash(&mintkeyset, &bm).unwrap();
                        (bm, signature)
                    })
                    .collect())
            });
        pdb.expect_store_new()
            .times(2)
            .returning(|p| Ok(p.y().unwrap()));

        let res = pocket(Arc::new(pdb), Arc::new(mdb))
            .finish_reclaims(Arc::new(connector))
            .await
            .unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!((res[0].0, res[0].1.amount), (uuid, Amount::from(10)));
    }

    #[tokio::test]
    async fn reclaim_mint_rejects_a_quote_id_that_does_not_commit_to_the_key() {
        let (info, _) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let secret = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
        let mut mdb = MockMintMeltRepository::new();
        mdb.expect_load_mint()
            .returning(move |qid| Ok(minted_record(qid, kid, secret)));
        let result = pocket(Arc::new(MockPocketRepository::new()), Arc::new(mdb))
            .reclaim_mint(
                Uuid::new_v4(),
                &test_kinfos(info),
                Arc::new(MockClowderMintConnector::new()),
            )
            .await;
        assert!(matches!(result, Err(Error::MintingError(_))));
    }

    #[tokio::test]
    async fn protest_mint_resolved() {
        let uuid = Uuid::new_v4();
        let amount = bitcoin::Amount::from_sat(24);
        let (info, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let premint = cdk00::PreMintSecrets::random(
            kid.into(),
            Amount::from(amount.to_sat()),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&bcr_wallet_core::util::to_keyset(
                &mintkeyset,
                None,
            )),
        )
        .unwrap();

        let blind_sigs: Vec<cdk00::BlindSignature> = premint
            .blinded_messages()
            .iter()
            .map(|bm| {
                bcr_common::core::signature::sign_ecash(&mintkeyset, bm)
                    .expect("signing should work")
            })
            .collect();

        let premint_clone = premint.clone();
        let mut mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();
        let mut beta_connector = MockClowderMintConnector::new();

        let dummy_sig = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64])
            .expect("valid sig bytes");
        let dummy_secret = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
        mdb.expect_load_mint().times(1).returning(move |_| {
            Ok(bcr_wallet_persistence::MintRecord {
                summary: MintSummary {
                    quote_id: uuid,
                    amount,
                    address: bitcoin::Address::from_str(
                        "tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0",
                    )
                    .unwrap(),
                    expiry: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                },
                premint: premint_clone.clone(),
                content: "dGVzdA==".to_string(),
                commitment: dummy_sig,
                ephemeral_secret: dummy_secret,
            })
        });

        beta_connector
            .expect_post_protest_mint()
            .times(1)
            .returning(move |_| Ok(ProtestOutcome::Resolved(blind_sigs.clone())));

        let keyset_clone = mintkeyset.clone();
        connector
            .expect_get_mint_keyset()
            .times(1)
            .with(eq(kid))
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&keyset_clone, None)));

        pdb.expect_store_new().returning(|p| {
            let y = p.y().expect("Hash to curve should not fail");
            Ok(y)
        });

        mdb.expect_store_mint()
            .withf(|_, _, _, _, premint, _, _, _| premint.is_empty())
            .times(1)
            .returning(|qid, _, _, _, _, _, _, _| Ok(qid));

        let pocket = pocket_with_beta(
            Arc::new(pdb),
            Arc::new(mdb),
            vec![Arc::new(beta_connector) as Arc<dyn crate::ClowderMintConnector>],
            random_alpha_id(),
        );
        let ProtestResult { status, result } = pocket
            .protest_mint(uuid, Arc::new(connector))
            .await
            .expect("protest_mint resolved works");

        assert!(matches!(status, wire_common::ProtestStatus::Resolved));
        let (minted_amount, ys) = result.expect("resolved should return proofs");
        assert_eq!(minted_amount, Amount::from(amount.to_sat()));
        assert!(!ys.is_empty());
    }

    #[tokio::test]
    async fn protest_mint_rabid() {
        let uuid = Uuid::new_v4();
        let amount = bitcoin::Amount::from_sat(24);
        let (info, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;

        let premint = cdk00::PreMintSecrets::random(
            kid.into(),
            Amount::from(amount.to_sat()),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&bcr_wallet_core::util::to_keyset(
                &mintkeyset,
                None,
            )),
        )
        .unwrap();

        let mut mdb = MockMintMeltRepository::new();
        let pdb = MockPocketRepository::new();
        let connector = MockClowderMintConnector::new();
        let mut beta_connector = MockClowderMintConnector::new();

        let dummy_sig = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64])
            .expect("valid sig bytes");
        let dummy_secret = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
        mdb.expect_load_mint().times(1).returning(move |_| {
            Ok(bcr_wallet_persistence::MintRecord {
                summary: MintSummary {
                    quote_id: uuid,
                    amount,
                    address: bitcoin::Address::from_str(
                        "tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0",
                    )
                    .unwrap(),
                    expiry: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                },
                premint: premint.clone(),
                content: "dGVzdA==".to_string(),
                commitment: dummy_sig,
                ephemeral_secret: dummy_secret,
            })
        });

        beta_connector
            .expect_post_protest_mint()
            .times(1)
            .returning(move |_| Ok(ProtestOutcome::Rabid));

        let pocket = pocket_with_beta(
            Arc::new(pdb),
            Arc::new(mdb),
            vec![Arc::new(beta_connector) as Arc<dyn crate::ClowderMintConnector>],
            random_alpha_id(),
        );
        let ProtestResult { status, result } = pocket
            .protest_mint(uuid, Arc::new(connector))
            .await
            .expect("protest_mint rabid works");

        assert!(matches!(status, wire_common::ProtestStatus::Rabid));
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn protest_swap_resolved() {
        let amount = Amount::from(24u64);
        let (info, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;

        // Generate input proofs that were committed
        let input_amounts = [Amount::from(16u64), Amount::from(8u64)];
        let input_proofs = core_tests::generate_random_ecash_proofs(&mintkeyset, &input_amounts);
        let input_ys: Vec<cashu::PublicKey> = input_proofs
            .iter()
            .map(|p| p.y().expect("y works"))
            .collect();
        let input_proofs_map: HashMap<cashu::PublicKey, cdk00::Proof> = input_proofs
            .iter()
            .map(|p| (p.y().unwrap(), p.clone()))
            .collect();

        // Generate premint secrets and sign them — these are the ORIGINAL blinding factors
        let premint = cdk00::PreMintSecrets::random(
            kid.into(),
            amount,
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&bcr_wallet_core::util::to_keyset(
                &mintkeyset,
                None,
            )),
        )
        .unwrap();
        let blind_sigs: Vec<cdk00::BlindSignature> = premint
            .blinded_messages()
            .iter()
            .map(|bm| {
                bcr_common::core::signature::sign_ecash(&mintkeyset, bm)
                    .expect("signing should work")
            })
            .collect();
        let stored_premints = HashMap::from([(kid, premint)]);

        // Create ephemeral keypair for the commitment record
        let ephemeral_keypair = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let ephemeral_secret = secp256k1::SecretKey::from_keypair(&ephemeral_keypair);
        let wallet_key =
            cashu::PublicKey::from(secp256k1::PublicKey::from_keypair(&ephemeral_keypair));

        let commitment_sig = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64])
            .expect("valid sig bytes");

        let mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut beta_connector = MockClowderMintConnector::new();
        let mut alpha_connector = MockClowderMintConnector::new();

        let record_inputs = input_ys.clone();
        let record_secret = ephemeral_secret;
        let record_commitment = commitment_sig;
        let record_wallet_key = wallet_key;
        let record_premints = stored_premints.clone();
        pdb.expect_load_commitment().times(1).returning(move |_| {
            Ok(bcr_wallet_persistence::SwapCommitmentRecord {
                inputs: record_inputs.clone(),
                outputs: vec![],
                expiry: 1000,
                commitment: record_commitment,
                ephemeral_secret: record_secret,
                body_content: "dGVzdA==".to_string(),
                wallet_key: record_wallet_key,
                premints: record_premints.clone(),
                input_proofs: vec![],
                transaction: None,
            })
        });

        let proofs_map = input_proofs_map.clone();
        pdb.expect_load_proofs()
            .times(1)
            .returning(move |_| Ok(proofs_map.clone()));

        // Beta handles the protest request
        beta_connector
            .expect_post_protest_swap()
            .times(1)
            .returning(move |_| {
                Ok(ProtestOutcome::Resolved(
                    blind_sigs.iter().cloned().map(Into::into).collect(),
                ))
            });
        setup_attestation_mock(&mut beta_connector);

        // Alpha handles keyset lookup (for unblinding); it is never asked to swap again
        let keyset_clone = mintkeyset.clone();
        alpha_connector
            .expect_get_mint_keyset()
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&keyset_clone, None)));

        pdb.expect_store_new().returning(|p| {
            let y = p.y().expect("Hash to curve should not fail");
            Ok(y)
        });

        pdb.expect_delete_commitment()
            .times(1)
            .returning(move |_| Ok(()));

        let alpha_id = bitcoin::secp256k1::PublicKey::from_keypair(
            &bitcoin::secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng()),
        );
        let pocket = pocket_with_beta(
            Arc::new(pdb),
            Arc::new(mdb),
            vec![Arc::new(beta_connector) as Arc<dyn crate::ClowderMintConnector>],
            alpha_id,
        );
        let ProtestResult { status, result } = pocket
            .protest_swap(commitment_sig, Arc::new(alpha_connector))
            .await
            .expect("protest_swap resolved works");

        assert!(matches!(status, wire_common::ProtestStatus::Resolved));
        let (swapped_amount, ys) = result.expect("resolved should return proofs");
        assert_eq!(swapped_amount, amount);
        assert!(!ys.is_empty());
    }

    #[tokio::test]
    async fn protest_swap_rabid() {
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();

        let input_amounts = [Amount::from(16u64), Amount::from(8u64)];
        let input_proofs = core_tests::generate_random_ecash_proofs(&mintkeyset, &input_amounts);
        let input_ys: Vec<cashu::PublicKey> = input_proofs
            .iter()
            .map(|p| p.y().expect("y works"))
            .collect();
        let input_proofs_map: HashMap<cashu::PublicKey, cdk00::Proof> = input_proofs
            .iter()
            .map(|p| (p.y().unwrap(), p.clone()))
            .collect();

        let ephemeral_keypair = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let ephemeral_secret = secp256k1::SecretKey::from_keypair(&ephemeral_keypair);
        let wallet_key =
            cashu::PublicKey::from(secp256k1::PublicKey::from_keypair(&ephemeral_keypair));

        let commitment_sig = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64])
            .expect("valid sig bytes");

        let mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut beta_connector = MockClowderMintConnector::new();
        let alpha_connector = MockClowderMintConnector::new();

        let record_inputs = input_ys.clone();
        let record_secret = ephemeral_secret;
        let record_commitment = commitment_sig;
        let record_wallet_key = wallet_key;
        pdb.expect_load_commitment().times(1).returning(move |_| {
            Ok(bcr_wallet_persistence::SwapCommitmentRecord {
                inputs: record_inputs.clone(),
                outputs: vec![],
                expiry: 1000,
                commitment: record_commitment,
                ephemeral_secret: record_secret,
                body_content: "dGVzdA==".to_string(),
                wallet_key: record_wallet_key,
                premints: HashMap::new(),
                input_proofs: vec![],
                transaction: None,
            })
        });

        let proofs_map = input_proofs_map.clone();
        pdb.expect_load_proofs()
            .times(1)
            .returning(move |_| Ok(proofs_map.clone()));
        let pending = input_proofs_map.clone();
        pdb.expect_load_proof()
            .returning(move |y| Ok((pending[&y].clone(), cdk07::State::PendingSpent)));
        pdb.expect_revert_pendingspent_to_unspent()
            .times(input_ys.len())
            .returning(move |y| Ok(input_proofs_map[&y].clone()));

        beta_connector
            .expect_post_protest_swap()
            .times(1)
            .returning(|_| Ok(ProtestOutcome::Rabid));

        let alpha_id = bitcoin::secp256k1::PublicKey::from_keypair(
            &bitcoin::secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng()),
        );
        let pocket = pocket_with_beta(
            Arc::new(pdb),
            Arc::new(mdb),
            vec![Arc::new(beta_connector) as Arc<dyn crate::ClowderMintConnector>],
            alpha_id,
        );
        let ProtestResult { status, result } = pocket
            .protest_swap(commitment_sig, Arc::new(alpha_connector))
            .await
            .expect("protest_swap rabid works");

        assert!(matches!(status, wire_common::ProtestStatus::Rabid));
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn protest_rabid_releases_swap_inputs() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[Amount::from(16u64), Amount::from(8u64)],
        );
        let ys: Vec<cashu::PublicKey> = proofs.iter().map(|p| p.y().unwrap()).collect();
        let pdb = in_memory_pdb();
        for proof in proofs {
            pdb.store_pendingspent(proof).await.unwrap();
        }
        let ephemeral = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let commitment = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64]).unwrap();
        pdb.store_commitment(bcr_wallet_persistence::SwapCommitmentRecord {
            inputs: ys.clone(),
            outputs: vec![],
            expiry: 1000,
            commitment,
            ephemeral_secret: secp256k1::SecretKey::from_keypair(&ephemeral),
            body_content: "dGVzdA==".to_string(),
            wallet_key: cashu::PublicKey::from(secp256k1::PublicKey::from_keypair(&ephemeral)),
            premints: HashMap::new(),
            input_proofs: vec![],
            transaction: None,
        })
        .await
        .unwrap();

        let mut beta = MockClowderMintConnector::new();
        beta.expect_post_protest_swap()
            .times(2)
            .returning(|_| Ok(ProtestOutcome::Rabid));
        let pocket = pocket_with_beta(
            pdb.clone(),
            Arc::new(MockMintMeltRepository::new()),
            vec![Arc::new(beta) as Arc<dyn crate::ClowderMintConnector>],
            random_alpha_id(),
        );
        let protest = || pocket.protest_swap(commitment, Arc::new(MockClowderMintConnector::new()));

        assert_eq!(
            protest().await.unwrap().status,
            wire_common::ProtestStatus::Rabid
        );
        assert_eq!(
            stored_states(pdb.as_ref(), &ys).await,
            vec![cdk07::State::Unspent; 2]
        );

        spend(pdb.as_ref(), &ys).await;
        assert_eq!(
            protest().await.unwrap().status,
            wire_common::ProtestStatus::Rabid
        );
        assert_eq!(
            stored_states(pdb.as_ref(), &ys).await,
            vec![cdk07::State::Spent; 2]
        );
    }

    #[tokio::test]
    async fn compute_send_costs_breaks_amount_ties_deterministically() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8u64); 8]);
        let expected = proofs.iter().map(|p| p.y().unwrap()).min().unwrap();

        let mut pdb = MockPocketRepository::new();
        pdb.expect_list_unspent()
            .returning(move || Ok(proofs.iter().map(|p| (p.y().unwrap(), p.clone())).collect()));

        let pocket = pocket(Arc::new(pdb), Arc::new(MockMintMeltRepository::new()));
        for _ in 0..8 {
            let (_, send_ref) = pocket
                .compute_send_costs(Amount::from(8u64), &k_infos)
                .await
                .expect("compute send costs works");
            match send_ref.plan {
                SendPlan::Ready { proofs } => assert_eq!(proofs, vec![expected]),
                SendPlan::NeedSwap { .. } => panic!("expected ready send plan"),
            }
        }
    }

    #[tokio::test]
    async fn recover_pending_stale_proofs_skips_reserved_until_released() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let proofs =
            core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8), Amount::from(16)]);
        let reserved_y = proofs[0].y().unwrap();
        let stale_y = proofs[1].y().unwrap();

        let mut pdb = MockPocketRepository::new();
        let mut seq = mockall::Sequence::new();
        let reserved = proofs[0].clone();
        pdb.expect_mark_as_pendingspent()
            .times(1)
            .in_sequence(&mut seq)
            .returning(move |_| Ok(vec![reserved.clone()]));
        pdb.expect_mark_as_pendingspent()
            .times(1)
            .in_sequence(&mut seq)
            .returning(move |_| {
                Err(bcr_wallet_persistence::error::Error::InvalidProofState(
                    reserved_y,
                ))
            });
        pdb.expect_list_pending()
            .times(2)
            .returning(move || Ok(proofs.iter().map(|p| (p.y().unwrap(), p.clone())).collect()));
        let pdb = Arc::new(pdb);
        let mut connector = MockClowderMintConnector::new();
        let mut seq = mockall::Sequence::new();
        connector
            .expect_post_check_state()
            .times(1)
            .in_sequence(&mut seq)
            .withf(move |req| req.ys == vec![stale_y])
            .returning(|_| Ok(vec![]));
        connector
            .expect_post_check_state()
            .times(1)
            .in_sequence(&mut seq)
            .withf(move |req| req.ys.len() == 2 && req.ys.contains(&reserved_y))
            .returning(|_| Ok(vec![]));
        let connector: Arc<dyn ClowderMintConnector> = Arc::new(connector);

        let pocket = pocket(pdb.clone(), Arc::new(MockMintMeltRepository::new()));
        let mut reservation = pocket.in_flight.reservation();
        reservation
            .reserve(pdb.as_ref(), vec![reserved_y])
            .await
            .expect("reserve works");
        let mut overlapping = pocket.in_flight.reservation();
        assert!(
            overlapping
                .reserve(pdb.as_ref(), vec![reserved_y])
                .await
                .is_err()
        );
        drop(overlapping);
        pocket
            .recover_pending_stale_proofs(&[], &k_infos, connector.clone(), test_swap_config())
            .await
            .expect("recover works");

        drop(reservation);
        pocket
            .recover_pending_stale_proofs(&[], &k_infos, connector, test_swap_config())
            .await
            .expect("recover works");
    }

    #[tokio::test]
    async fn compute_send_costs_spends_earliest_expiring_keyset_first() {
        let (expiring, expiring_keyset) = core_tests::generate_random_ecash_keyset();
        let (lasting, lasting_keyset) = core_tests::generate_random_ecash_keyset();
        let mut k_infos = test_kinfos(expiring);
        k_infos
            .values_mut()
            .for_each(|info| info.final_expiry = Some(1));
        k_infos.extend(test_kinfos(lasting));
        let mut proofs =
            core_tests::generate_random_ecash_proofs(&lasting_keyset, &[Amount::from(8u64); 4]);
        let expiring_proofs =
            core_tests::generate_random_ecash_proofs(&expiring_keyset, &[Amount::from(8u64)]);
        let expected = expiring_proofs[0].y().unwrap();
        proofs.extend(expiring_proofs);

        let mut pdb = MockPocketRepository::new();
        pdb.expect_list_unspent()
            .returning(move || Ok(proofs.iter().map(|p| (p.y().unwrap(), p.clone())).collect()));

        let pocket = pocket(Arc::new(pdb), Arc::new(MockMintMeltRepository::new()));
        let (_, send_ref) = pocket
            .compute_send_costs(Amount::from(8u64), &k_infos)
            .await
            .expect("compute send costs works");
        match send_ref.plan {
            SendPlan::Ready { proofs } => assert_eq!(proofs, vec![expected]),
            SendPlan::NeedSwap { .. } => panic!("expected ready send plan"),
        }
    }

    fn credit_infos(info: bcr_common::ecash::MintKeySetInfo) -> HashMap<ecash::Id, KeySetInfo> {
        let mut k_infos = test_kinfos(info);
        k_infos
            .values_mut()
            .for_each(|info| info.final_expiry = Some(u64::MAX));
        k_infos
    }

    async fn stored_pocket(proofs: Vec<cdk00::Proof>) -> super::Pocket {
        let pdb = in_memory_pdb();
        for proof in proofs {
            pdb.store_new(proof).await.unwrap();
        }
        pocket(pdb, Arc::new(MockMintMeltRepository::new()))
    }

    #[tokio::test]
    async fn compute_melt_costs_without_rate_never_prices_credit() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = credit_infos(info);
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(128u64)]);
        let pocket = stored_pocket(proofs).await;
        let (_, send_ref, fee) = pocket
            .compute_melt_costs(104, 0, &k_infos)
            .await
            .expect("compute melt costs works");
        assert_eq!(fee, 0);
        assert_eq!(send_ref.target_amount, Amount::from(104u64));
    }

    #[tokio::test]
    async fn compute_melt_costs_debit_only_has_no_credit_fee() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(128u64)]);
        let pocket = stored_pocket(proofs).await;
        let (_, send_ref, fee) = pocket
            .compute_melt_costs(104, 100, &k_infos)
            .await
            .expect("compute melt costs works");
        assert_eq!(fee, 0);
        assert_eq!(send_ref.target_amount, Amount::from(104u64));
    }

    #[tokio::test]
    async fn compute_melt_costs_credit_only_settles_on_rounded_up_fee() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = credit_infos(info);
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(128u64)]);
        let pocket = stored_pocket(proofs).await;
        let (_, send_ref, fee) = pocket
            .compute_melt_costs(104, 100, &k_infos)
            .await
            .expect("compute melt costs works");
        assert_eq!(fee, 12);
        assert_eq!(send_ref.target_amount, Amount::from(116u64));
    }

    #[tokio::test]
    async fn compute_melt_costs_settles_a_large_credit_melt() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = credit_infos(info);
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(512u64); 50]);
        let pocket = stored_pocket(proofs).await;
        let (_, send_ref, fee) = pocket
            .compute_melt_costs(10_000, 500, &k_infos)
            .await
            .expect("compute melt costs works");
        assert_eq!(fee, u64::from(send_ref.target_amount).div_ceil(2));
        assert_eq!(u64::from(send_ref.target_amount), 10_000 + fee);
    }

    #[tokio::test]
    async fn compute_melt_costs_credit_balance_short_by_the_fee_is_insufficient() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = credit_infos(info);
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[
                Amount::from(64u64),
                Amount::from(32u64),
                Amount::from(16u64),
                Amount::from(2u64),
                Amount::from(1u64),
            ],
        );
        let pocket = stored_pocket(proofs).await;
        let result = pocket.compute_melt_costs(104, 100, &k_infos).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn compute_melt_costs_prices_only_the_credit_share_of_a_mixed_payment() {
        let (credit, credit_keyset) = core_tests::generate_random_ecash_keyset();
        let (debit, debit_keyset) = core_tests::generate_random_ecash_keyset();
        let mut k_infos = credit_infos(credit);
        k_infos.extend(test_kinfos(debit));
        let mut proofs =
            core_tests::generate_random_ecash_proofs(&credit_keyset, &[Amount::from(16u64)]);
        proofs.extend(core_tests::generate_random_ecash_proofs(
            &debit_keyset,
            &[Amount::from(16u64)],
        ));
        let pocket = stored_pocket(proofs).await;
        let (_, send_ref, fee) = pocket
            .compute_melt_costs(20, 100, &k_infos)
            .await
            .expect("compute melt costs works");
        assert_eq!(fee, 1);
        assert_eq!(send_ref.target_amount, Amount::from(21u64));
    }

    #[tokio::test]
    async fn compute_melt_costs_settles_when_the_fee_needs_more_credit() {
        let (credit, credit_keyset) = core_tests::generate_random_ecash_keyset();
        let (debit, debit_keyset) = core_tests::generate_random_ecash_keyset();
        let mut k_infos = credit_infos(credit);
        k_infos.extend(test_kinfos(debit));
        let mut proofs =
            core_tests::generate_random_ecash_proofs(&credit_keyset, &[Amount::from(512u64); 3]);
        proofs.extend(core_tests::generate_random_ecash_proofs(
            &debit_keyset,
            &[Amount::from(512u64); 2],
        ));
        let pocket = stored_pocket(proofs).await;
        for (base, fee) in [(1024, 0), (1450, 48), (1484, 52), (1485, 52), (2406, 154)] {
            let (_, send_ref, credit_fee) = pocket
                .compute_melt_costs(base, 100, &k_infos)
                .await
                .expect("compute melt costs works");
            assert_eq!((base, credit_fee), (base, fee));
            assert_eq!(u64::from(send_ref.target_amount), base + fee);
        }
        assert!(
            pocket
                .compute_melt_costs(2407, 100, &k_infos)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn compute_melt_costs_spends_debit_before_credit() {
        let (credit, credit_keyset) = core_tests::generate_random_ecash_keyset();
        let (debit, debit_keyset) = core_tests::generate_random_ecash_keyset();
        let mut k_infos = credit_infos(credit);
        k_infos.extend(test_kinfos(debit));
        let credit_proofs =
            core_tests::generate_random_ecash_proofs(&credit_keyset, &[Amount::from(8u64)]);
        let debit_proofs =
            core_tests::generate_random_ecash_proofs(&debit_keyset, &[Amount::from(32u64)]);
        let debit_ys: Vec<cashu::PublicKey> = debit_proofs.iter().map(|p| p.y().unwrap()).collect();
        let mut proofs = credit_proofs;
        proofs.extend(debit_proofs);
        let pocket = stored_pocket(proofs).await;
        let (_, send_ref, fee) = pocket
            .compute_melt_costs(20, 100, &k_infos)
            .await
            .expect("compute melt costs works");
        assert_eq!(fee, 0);
        assert_eq!(send_ref.target_amount, Amount::from(20u64));
        let SendPlan::NeedSwap { inputs, .. } = send_ref.plan else {
            panic!("a 32 debit proof swaps for a 20 payment");
        };
        assert_eq!(inputs, debit_ys);
    }

    #[tokio::test]
    async fn compute_melt_costs_without_rate_spends_debit_first() {
        let (credit, credit_keyset) = core_tests::generate_random_ecash_keyset();
        let (debit, debit_keyset) = core_tests::generate_random_ecash_keyset();
        let mut k_infos = credit_infos(credit);
        k_infos
            .values_mut()
            .for_each(|info| info.final_expiry = Some(u64::MAX - 1));
        k_infos.extend(test_kinfos(debit));
        let credit_proofs =
            core_tests::generate_random_ecash_proofs(&credit_keyset, &[Amount::from(32u64)]);
        let debit_proofs =
            core_tests::generate_random_ecash_proofs(&debit_keyset, &[Amount::from(32u64)]);
        let debit_ys: Vec<cashu::PublicKey> = debit_proofs.iter().map(|p| p.y().unwrap()).collect();
        let mut proofs = credit_proofs;
        proofs.extend(debit_proofs);
        let pocket = stored_pocket(proofs).await;
        let (_, send_ref, _) = pocket
            .compute_melt_costs(20, 0, &k_infos)
            .await
            .expect("compute melt costs works");
        let SendPlan::NeedSwap { inputs, .. } = send_ref.plan else {
            panic!("a 32 proof swaps for a 20 payment");
        };
        assert_eq!(inputs, debit_ys);
    }

    #[tokio::test]
    async fn compute_melt_costs_settles_on_an_exact_input_plan() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = credit_infos(info);
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8u64)]);
        let ys: Vec<cashu::PublicKey> = proofs.iter().map(|p| p.y().unwrap()).collect();
        let pocket = stored_pocket(proofs).await;
        let (_, send_ref, fee) = pocket
            .compute_melt_costs(7, 125, &k_infos)
            .await
            .expect("compute melt costs works");
        assert_eq!(fee, 1);
        let SendPlan::Ready { proofs } = send_ref.plan else {
            panic!("the 8 proof pays 7 plus the fee exactly");
        };
        assert_eq!(proofs, ys);
    }

    #[tokio::test]
    async fn compute_melt_costs_rejects_an_overflowing_credit_fee() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = credit_infos(info);
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(128u64)]);
        let pocket = stored_pocket(proofs).await;
        let result = pocket.compute_melt_costs(104, u64::MAX, &k_infos).await;
        assert!(matches!(result, Err(Error::MintingError(_))));
    }

    #[tokio::test]
    async fn compute_send_costs_ready() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let target = Amount::from(24u64);
        let amounts = [Amount::from(8u64), Amount::from(16u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);

        let mut pdb = MockPocketRepository::new();
        let mdb = MockMintMeltRepository::new();

        let proofs_clone = proofs.clone();
        pdb.expect_list_unspent().times(1).returning(move || {
            let mut map = HashMap::new();
            for proof in &proofs_clone {
                map.insert(proof.y().unwrap(), proof.clone());
            }
            Ok(map)
        });

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let (summary, send_ref) = pocket
            .compute_send_costs(target, &k_infos)
            .await
            .expect("compute send costs works");

        assert_eq!(summary.amount, target);
        assert_eq!(summary.unit, CurrencyUnit::Sat);
        assert_eq!(send_ref.target_amount, target);

        match send_ref.plan {
            SendPlan::Ready { proofs: selected } => {
                assert_eq!(selected.len(), 2);
                let expected: Vec<_> = proofs.iter().map(|p| p.y().unwrap()).collect();
                for y in expected {
                    assert!(selected.contains(&y));
                }
            }
            SendPlan::NeedSwap { .. } => panic!("expected ready send plan"),
        }
    }

    #[tokio::test]
    async fn compute_send_costs_need_swap_after_collecting_input() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);

        // smallest first approach
        // 8 + 16 + 32 = 48, swap with 1 fee, 41 payment, 6 change
        let target = Amount::from(41u64);
        let amounts = [Amount::from(8u64), Amount::from(16u64), Amount::from(32u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);

        let mut pdb = MockPocketRepository::new();
        let mdb = MockMintMeltRepository::new();

        let proofs_clone = proofs.clone();
        pdb.expect_list_unspent().times(1).returning(move || {
            let mut map = HashMap::new();
            for proof in &proofs_clone {
                map.insert(proof.y().unwrap(), proof.clone());
            }
            Ok(map)
        });

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let (summary, send_ref) = pocket
            .compute_send_costs(target, &k_infos)
            .await
            .expect("compute send costs works");

        assert_eq!(summary.amount, target);
        assert_eq!(summary.unit, CurrencyUnit::Sat);
        assert_eq!(send_ref.target_amount, target);

        match send_ref.plan {
            SendPlan::NeedSwap {
                inputs,
                target,
                estimated_fee,
                ..
            } => {
                assert_eq!(inputs.len(), amounts.len());
                assert_eq!(target, Amount::from(41u64));
                assert_eq!(summary.fees.swap, estimated_fee);
            }
            SendPlan::Ready { .. } => panic!("expected swap send plan"),
        }
    }

    #[tokio::test]
    async fn compute_send_costs_need_swap_small_over() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);

        // swap 16+8
        let target = Amount::from(23u64);
        let amounts = [Amount::from(8u64), Amount::from(16u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);

        let mut pdb = MockPocketRepository::new();
        let mdb = MockMintMeltRepository::new();

        let proofs_clone = proofs.clone();

        pdb.expect_list_unspent().times(1).returning(move || {
            let mut map = HashMap::new();
            for proof in &proofs_clone {
                map.insert(proof.y().unwrap(), proof.clone());
            }
            Ok(map)
        });

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let (summary, send_ref) = pocket
            .compute_send_costs(target, &k_infos)
            .await
            .expect("compute send costs works");

        assert_eq!(summary.amount, target);
        assert_eq!(summary.unit, CurrencyUnit::Sat);
        assert_eq!(send_ref.target_amount, target);

        match send_ref.plan {
            SendPlan::NeedSwap {
                inputs,
                target,
                estimated_fee,
                ..
            } => {
                assert_eq!(inputs.len(), amounts.len());
                assert_eq!(target, Amount::from(23u64));
                assert_eq!(summary.fees.swap, estimated_fee);
            }
            SendPlan::Ready { .. } => panic!("expected swap send plan"),
        }
    }

    #[tokio::test]
    async fn compute_send_costs_errors_without_funds() {
        let (info, _keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);

        let mut pdb = MockPocketRepository::new();
        let mdb = MockMintMeltRepository::new();

        pdb.expect_list_unspent()
            .times(1)
            .returning(|| Ok(HashMap::new()));

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let result = pocket
            .compute_send_costs(Amount::from(1u64), &k_infos)
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn check_pending_mint_success() {
        let qid = Uuid::new_v4();
        let amount = bitcoin::Amount::from_sat(24);

        let (info, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;

        let premint = cdk00::PreMintSecrets::random(
            kid.into(),
            Amount::from(amount.to_sat()),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&bcr_wallet_core::util::to_keyset(
                &mintkeyset,
                None,
            )),
        )
        .unwrap();

        let blind_sigs: Vec<cdk00::BlindSignature> = premint
            .blinded_messages()
            .iter()
            .map(|bm| bcr_common::core::signature::sign_ecash(&mintkeyset, bm).unwrap())
            .collect();

        let mut mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();

        let premint_clone = premint.clone();
        let dummy_sig = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64]).unwrap();
        let dummy_secret = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();

        mdb.expect_load_mint().times(1).returning(move |_| {
            Ok(bcr_wallet_persistence::MintRecord {
                summary: MintSummary {
                    quote_id: qid,
                    amount,
                    address: valid_payment_address_testnet(),
                    expiry: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                },
                premint: premint_clone.clone(),
                content: "dGVzdA==".to_string(),
                commitment: dummy_sig,
                ephemeral_secret: dummy_secret,
            })
        });

        connector
            .expect_post_mint_onchain()
            .times(1)
            .returning(move |_| {
                Ok(OnchainMintResponse {
                    signatures: blind_sigs.clone(),
                })
            });

        let keyset_clone = mintkeyset.clone();
        connector
            .expect_get_mint_keyset()
            .times(1)
            .with(eq(kid))
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&keyset_clone, None)));

        pdb.expect_store_new().returning(|p| {
            let y = p.y().unwrap();
            Ok(y)
        });

        mdb.expect_store_mint()
            .withf(|_, _, _, _, premint, _, _, _| premint.is_empty())
            .times(1)
            .returning(|qid, _, _, _, _, _, _, _| Ok(qid));

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));

        let result = pocket
            .check_pending_mint(qid, Arc::new(connector))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(result.amount, Amount::from(amount.to_sat()));
        assert_eq!(result.fee, Amount::ZERO);
        assert!(!result.ys.is_empty());
    }

    #[tokio::test]
    async fn check_pending_mint_overflowing_signature_amounts_returns_error_not_panic() {
        let qid = Uuid::new_v4();
        let amount = bitcoin::Amount::from_sat(3);
        let (info, mintkeyset) = crate::pocket::test_utils::tests::generate_wide_ecash_keyset();
        let kid = info.id;
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let premint = cdk00::PreMintSecrets::random(
            kid.into(),
            Amount::from(amount.to_sat()),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&keyset),
        )
        .unwrap();
        let blind_sigs: Vec<cdk00::BlindSignature> = premint
            .blinded_messages()
            .into_iter()
            .map(|bm| {
                let huge = cdk00::BlindedMessage {
                    amount: Amount::from(1u64 << 63),
                    ..bm
                };
                bcr_common::core::signature::sign_ecash(&mintkeyset, &huge).unwrap()
            })
            .collect();
        assert_eq!(blind_sigs.len(), 2);

        let mut mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();
        let dummy_sig = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64]).unwrap();
        let dummy_secret = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
        mdb.expect_load_mint().times(1).returning(move |_| {
            Ok(bcr_wallet_persistence::MintRecord {
                summary: MintSummary {
                    quote_id: qid,
                    amount,
                    address: valid_payment_address_testnet(),
                    expiry: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                },
                premint: premint.clone(),
                content: "dGVzdA==".to_string(),
                commitment: dummy_sig,
                ephemeral_secret: dummy_secret,
            })
        });
        connector
            .expect_post_mint_onchain()
            .times(1)
            .returning(move |_| {
                Ok(OnchainMintResponse {
                    signatures: blind_sigs.clone(),
                })
            });
        connector
            .expect_get_mint_keyset()
            .returning(move |_| Ok(keyset.clone()));
        pdb.expect_store_new().times(0);
        mdb.expect_delete_mint().times(0);

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let result = pocket.check_pending_mint(qid, Arc::new(connector)).await;

        assert!(matches!(result, Err(Error::MintingError(_))));
    }

    #[tokio::test]
    async fn check_pending_mint_returns_error_when_minting_fails() {
        let qid = Uuid::new_v4();
        let amount = bitcoin::Amount::from_sat(24);

        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;

        let premint = cdk00::PreMintSecrets::random(
            kid.into(),
            Amount::from(amount.to_sat()),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&bcr_wallet_core::util::to_keyset(
                &keyset, None,
            )),
        )
        .unwrap();

        let mut mdb = MockMintMeltRepository::new();
        let pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();

        let dummy_sig = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64]).unwrap();
        let dummy_secret = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();

        mdb.expect_load_mint().times(1).returning(move |_| {
            Ok(bcr_wallet_persistence::MintRecord {
                summary: MintSummary {
                    quote_id: qid,
                    amount,
                    address: valid_payment_address_testnet(),
                    expiry: time::OffsetDateTime::now_utc().unix_timestamp() as u64,
                },
                premint: premint.clone(),
                content: "dGVzdA==".to_string(),
                commitment: dummy_sig,
                ephemeral_secret: dummy_secret,
            })
        });

        connector
            .expect_post_mint_onchain()
            .times(1)
            .returning(|_| Err(Error::MintingError("not paid yet".to_string())));

        mdb.expect_delete_mint().times(0);

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));

        let result = pocket.check_pending_mint(qid, Arc::new(connector)).await;

        assert!(matches!(result, Err(Error::MintingError(_))));
    }

    #[tokio::test]
    async fn prepare_onchain_melt_ready_success() {
        for unit in [CurrencyUnit::Sat, CurrencyUnit::Eur] {
            assert_prepare_onchain_melt_ready_success(unit, 24, 0, 0).await;
        }
    }

    #[tokio::test]
    async fn prepare_onchain_melt_pays_the_credit_fee() {
        assert_prepare_onchain_melt_ready_success(CurrencyUnit::Sat, 23, 30, 1).await;
    }

    async fn assert_prepare_onchain_melt_ready_success(
        unit: CurrencyUnit,
        amount: u64,
        credit_fee_ppk: u64,
        credit_fee: u64,
    ) {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let mut k_infos = if credit_fee_ppk > 0 {
            credit_infos(info)
        } else {
            test_kinfos(info)
        };

        for info in k_infos.values_mut() {
            info.unit = ecash::CurrencyUnit::new(&unit.to_string()).unwrap();
        }

        let network_fee = 3;
        let melt_fee = 1;
        let quote_id = Uuid::new_v4();
        let expiry = 999999;
        let offered_amount = bitcoin::Amount::from_sat(amount);

        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[Amount::from(4), Amount::from(8), Amount::from(16)],
        );

        let proofs_by_y: HashMap<_, _> = proofs
            .iter()
            .cloned()
            .map(|p| (p.y().unwrap(), p))
            .collect();

        let mut pdb = MockPocketRepository::new();
        let mdb = MockMintMeltRepository::new();
        let mut connector = MockClowderMintConnector::new();

        let unspent = proofs_by_y.clone();
        pdb.expect_list_unspent()
            .returning(move || Ok(unspent.clone()));

        let stored = proofs_by_y.clone();
        pdb.expect_load_proofs()
            .returning(move |ys| Ok(ys.iter().map(|y| (*y, stored[y].clone())).collect()));

        let pending = proofs_by_y.clone();
        pdb.expect_mark_as_pendingspent()
            .times(1)
            .returning(move |ys| Ok(ys.iter().map(|y| pending[y].clone()).collect()));

        connector
            .expect_post_melt_quote_onchain()
            .times(1)
            .withf(move |inputs, a, nf, mf, cf, _, _, _| {
                let total: u64 = inputs.iter().map(|p| u64::from(p.amount)).sum();
                total == amount + network_fee + melt_fee + credit_fee
                    && *cf == bitcoin::Amount::from_sat(credit_fee)
                    && *a == bitcoin::Amount::from_sat(amount)
                    && *nf == bitcoin::Amount::from_sat(network_fee)
                    && *mf == bitcoin::Amount::from_sat(melt_fee)
            })
            .returning(move |_, _, _, _, _, _, _, _| {
                Ok(MeltQuoteResult {
                    quote_id,
                    expiry,
                    commitment: cashu::SecretKey::generate().sign(&[0; 32]).unwrap(),
                    ephemeral_secret: secp256k1::SecretKey::from_keypair(
                        &secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng()),
                    ),
                    body_content: mock_melt_commitment_body(quote_id, offered_amount.to_sat()),
                })
            });

        let pocket = pocket_with_unit(unit, Arc::new(pdb), Arc::new(mdb));

        let summary = pocket
            .prepare_onchain_melt(
                valid_payment_address_testnet().assume_checked().to_string(),
                amount,
                network_fee,
                melt_fee,
                credit_fee_ppk,
                &k_infos,
                Arc::new(connector),
                test_swap_config(),
            )
            .await
            .unwrap();

        assert_eq!(summary.amount, Amount::from(amount));
        assert_eq!(summary.expiry, expiry);
        assert_eq!(summary.fees.network, Amount::from(network_fee));
        assert_eq!(summary.fees.melt, Amount::from(melt_fee + credit_fee));
        assert_eq!(summary.fees.swap, Amount::ZERO);
        assert_eq!(summary.unit, pocket.unit);

        let melt_ref = pocket.prepared_melts.take(summary.request_id).unwrap();
        assert_eq!(melt_ref.rid, summary.request_id);
        assert_eq!(melt_ref.commitment.quote_id, quote_id);
    }

    #[tokio::test]
    async fn prepared_sends_are_independent() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[Amount::from(4), Amount::from(4), Amount::from(16)],
        );
        let by_y: HashMap<_, _> = proofs
            .iter()
            .cloned()
            .map(|p| (p.y().unwrap(), p))
            .collect();

        let mut pdb = MockPocketRepository::new();
        let unspent = by_y.clone();
        pdb.expect_list_unspent()
            .times(2)
            .returning(move || Ok(unspent.clone()));
        let pending = by_y.clone();
        pdb.expect_mark_as_pendingspent()
            .times(2)
            .returning(move |ys| Ok(ys.iter().map(|y| pending[y].clone()).collect()));

        let pocket = pocket(Arc::new(pdb), Arc::new(MockMintMeltRepository::new()));
        let first = pocket
            .prepare_send(Amount::from(4), &k_infos)
            .await
            .unwrap();
        let second = pocket
            .prepare_send(Amount::from(4), &k_infos)
            .await
            .unwrap();
        assert_ne!(first.request_id, second.request_id);

        let client =
            || -> Arc<dyn ClowderMintConnector> { Arc::new(MockClowderMintConnector::new()) };
        pocket
            .send_proofs(first.request_id, &k_infos, client(), test_swap_config())
            .await
            .expect("first prepared send is still payable");
        pocket
            .send_proofs(second.request_id, &k_infos, client(), test_swap_config())
            .await
            .expect("second prepared send is payable");
        let again = pocket
            .send_proofs(first.request_id, &k_infos, client(), test_swap_config())
            .await;
        assert!(matches!(again, Err(Error::NoPrepareRef(id)) if id == first.request_id));
    }

    #[tokio::test]
    async fn prepared_send_wrong_id_keeps_entries() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(4)]);
        let by_y: HashMap<_, _> = proofs
            .iter()
            .cloned()
            .map(|p| (p.y().unwrap(), p))
            .collect();
        let mut pdb = MockPocketRepository::new();
        pdb.expect_list_unspent()
            .times(1)
            .returning(move || Ok(by_y.clone()));
        let pocket = pocket(Arc::new(pdb), Arc::new(MockMintMeltRepository::new()));
        let summary = pocket
            .prepare_send(Amount::from(4), &k_infos)
            .await
            .unwrap();

        let client: Arc<dyn ClowderMintConnector> = Arc::new(MockClowderMintConnector::new());
        let other = Uuid::new_v4();
        let res = pocket
            .send_proofs(other, &k_infos, client, test_swap_config())
            .await;
        assert!(matches!(res, Err(Error::NoPrepareRef(id)) if id == other));
        assert!(pocket.prepared_sends.take(summary.request_id).is_some());
    }

    #[tokio::test]
    async fn prepared_melts_are_independent() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[Amount::from(4), Amount::from(8), Amount::from(16)],
        );
        let by_y: HashMap<_, _> = proofs
            .iter()
            .cloned()
            .map(|p| (p.y().unwrap(), p))
            .collect();
        let offered = bitcoin::Amount::from_sat(12);

        let mut pdb = MockPocketRepository::new();
        let mut connector = MockClowderMintConnector::new();

        let unspent = by_y.clone();
        pdb.expect_list_unspent()
            .times(2)
            .returning(move || Ok(unspent.clone()));
        let pending = by_y.clone();
        pdb.expect_mark_as_pendingspent()
            .times(2)
            .returning(move |ys| Ok(ys.iter().map(|y| pending[y].clone()).collect()));
        connector
            .expect_post_melt_quote_onchain()
            .times(2)
            .returning(move |_, _, _, _, _, _, _, _| {
                let quote_id = Uuid::new_v4();
                Ok(MeltQuoteResult {
                    quote_id,
                    expiry: 999999,
                    commitment: cashu::SecretKey::generate().sign(&[0; 32]).unwrap(),
                    ephemeral_secret: secp256k1::SecretKey::from_keypair(
                        &secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng()),
                    ),
                    body_content: mock_melt_commitment_body(quote_id, offered.to_sat()),
                })
            });
        pdb.expect_load_proofs()
            .times(2)
            .returning(|_| Ok(HashMap::new()));
        connector
            .expect_post_melt_onchain()
            .times(2)
            .returning(|_| {
                Ok(wire_melt::MeltOnchainResponse {
                    txid: bitcoin::Txid::all_zeros(),
                })
            });
        let mut mdb = MockMintMeltRepository::new();
        mdb.expect_store_melt_commitment()
            .times(2)
            .returning(|_| Ok(()));

        let connector: Arc<dyn ClowderMintConnector> = Arc::new(connector);
        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let prepare = || {
            pocket.prepare_onchain_melt(
                valid_payment_address_testnet().assume_checked().to_string(),
                12,
                0,
                0,
                0,
                &k_infos,
                connector.clone(),
                test_swap_config(),
            )
        };
        let first = prepare().await.unwrap();
        let second = prepare().await.unwrap();
        assert_ne!(first.request_id, second.request_id);

        pocket
            .pay_onchain_melt(first.request_id, connector.clone())
            .await
            .expect("first prepared melt is still payable");
        pocket
            .pay_onchain_melt(second.request_id, connector.clone())
            .await
            .expect("second prepared melt is payable");
        let again = pocket
            .pay_onchain_melt(first.request_id, connector.clone())
            .await;
        assert!(matches!(again, Err(Error::NoPrepareRef(id)) if id == first.request_id));
    }

    #[tokio::test]
    async fn prepare_onchain_melt_rejects_invalid_address() {
        let (info, _keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);

        let pdb = MockPocketRepository::new();
        let mdb = MockMintMeltRepository::new();
        let connector = MockClowderMintConnector::new();

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));

        let result = pocket
            .prepare_onchain_melt(
                "invalid-bitcoin-address".to_string(),
                24,
                2,
                1,
                0,
                &k_infos,
                Arc::new(connector),
                test_swap_config(),
            )
            .await;

        assert!(matches!(result, Err(Error::MintingError(_))));
    }

    #[tokio::test]
    async fn clean_up_spent_proofs_all_spent_deleted() {
        let (_info, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs =
            core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8), Amount::from(16)]);

        let spent_map: HashMap<_, _> = proofs.iter().map(|p| (p.y().unwrap(), p.clone())).collect();

        let ys: Vec<_> = spent_map.keys().cloned().collect();

        let mut pdb = MockPocketRepository::new();
        let mdb = MockMintMeltRepository::new();
        let mut connector = MockClowderMintConnector::new();

        let spent_clone = spent_map.clone();
        pdb.expect_list_spent()
            .times(1)
            .returning(move || Ok(spent_clone.clone()));

        connector
            .expect_post_check_state()
            .times(1)
            .returning(move |_| {
                Ok(ys
                    .iter()
                    .map(|y| cdk07::ProofState {
                        y: *y,
                        state: cdk07::State::Spent,
                        witness: None,
                    })
                    .collect())
            });

        pdb.expect_delete_proof().times(2).returning(|_| Ok(None));

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));

        let cleaned = pocket
            .clean_up_spent_proofs(Arc::new(connector))
            .await
            .unwrap();

        assert_eq!(cleaned, 2);
    }

    #[tokio::test]
    async fn swap_to_unlocked_substitute_proofs_returns_payment_and_stores_change() {
        let (info, mint_keyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;

        let keysets_info = test_kinfos(info);
        let keyset = bcr_wallet_core::util::to_keyset(&mint_keyset, None);
        let keysets = HashMap::from([(kid, keyset)]);

        // 24 total, 16 payment, 8 change
        let input_proofs = core_tests::generate_random_ecash_proofs(
            &mint_keyset,
            &[Amount::from(8u64), Amount::from(16u64)],
        );

        let send_amount = Amount::from(16u64);
        let expected_change_amount = Amount::from(8u64);

        let substitute_keypair = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let substitute_clowder_id = secp256k1::PublicKey::from_keypair(&substitute_keypair);
        let mdb = MockMintMeltRepository::new();
        let mut pdb = MockPocketRepository::new();
        pdb.expect_reserve_counter().returning(|_, _| Ok(0));
        pdb.expect_mark_reservations_sent()
            .times(1)
            .returning(|_| Ok(()));
        pdb.expect_clear_reservations()
            .times(1)
            .returning(|_| Ok(()));
        let mut substitute_client = MockClowderMintConnector::new();

        substitute_client
            .expect_post_swap_commitment()
            .times(1)
            .returning(|_, _, _, _, _| Ok(mock_commitment_result()));

        let signing_keyset = mint_keyset.clone();
        substitute_client
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_inputs, outputs, _commitment| {
                let amounts = outputs
                    .iter()
                    .map(|output| output.amount)
                    .collect::<Vec<_>>();

                Ok(core_tests::generate_ecash_signatures(
                    &signing_keyset,
                    &amounts,
                ))
            });

        // collect stored changed proofs
        let stored_foreign_proofs = Arc::new(Mutex::new(Vec::<ForeignMintProof>::new()));
        let stored_foreign_proofs_clone = stored_foreign_proofs.clone();
        let expected_clowder_id = substitute_clowder_id;

        pdb.expect_store_foreign_mint_proof()
            .times(1)
            .returning(move |foreign_proof| {
                assert_eq!(foreign_proof.clowder_id, expected_clowder_id);
                assert!(matches!(
                    foreign_proof.reason,
                    ForeignMintProofReason::MintOffline
                ));
                assert!(foreign_proof.proof.witness.is_none());

                let y = foreign_proof
                    .proof
                    .y()
                    .expect("stored change proof has valid y");

                stored_foreign_proofs_clone
                    .lock()
                    .expect("stored proof mutex")
                    .push(foreign_proof);

                Ok(y)
            });

        let swap_config = test_swap_config();
        let mut beta_connector = MockClowderMintConnector::new();
        setup_attestation_mock(&mut beta_connector);
        let beta_provider = RandomBetaProvider::new(
            vec![Arc::new(beta_connector) as Arc<dyn crate::ClowderMintConnector>],
            swap_config.alpha_pk,
        )
        .expect("can create beta provider");

        let pocket = pocket(Arc::new(pdb), Arc::new(mdb));
        let payment_proofs = pocket
            .swap_to_unlocked_substitute_proofs(
                input_proofs,
                &keysets_info,
                keysets,
                Arc::new(substitute_client),
                substitute_clowder_id,
                beta_provider,
                send_amount,
                swap_config,
            )
            .await
            .expect("swap to unlocked substitute proofs works");

        assert_eq!(payment_proofs.total_amount().unwrap(), send_amount);
        assert!(
            payment_proofs
                .iter()
                .all(|proof| { proof.witness.is_none() && proof.p2pk_e.is_none() })
        );

        let stored_foreign_proofs = stored_foreign_proofs.lock().expect("stored proof mutex");
        assert_eq!(stored_foreign_proofs.len(), 1);
        assert_eq!(
            stored_foreign_proofs
                .iter()
                .map(|entry| entry.proof.clone())
                .collect::<Vec<_>>()
                .total_amount()
                .unwrap(),
            expected_change_amount
        );

        // payment_proofs + stored_foreign_proofs = total amount
        assert_eq!(
            payment_proofs.total_amount().unwrap()
                + stored_foreign_proofs
                    .iter()
                    .map(|fmp| fmp.proof.clone())
                    .collect::<Vec<_>>()
                    .total_amount()
                    .unwrap(),
            Amount::from(24u64)
        );
    }

    #[tokio::test]
    async fn prepared_sends_never_share_proofs() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let proofs = core_tests::generate_random_ecash_proofs(
            &keyset,
            &[Amount::from(4), Amount::from(4), Amount::from(16)],
        );
        let pdb = in_memory_pdb();
        for p in proofs {
            pdb.store_new(p).await.unwrap();
        }
        let pocket = pocket(pdb.clone(), Arc::new(MockMintMeltRepository::new()));
        let a = pocket
            .prepare_send(Amount::from(4), &k_infos)
            .await
            .unwrap();
        let b = pocket
            .prepare_send(Amount::from(4), &k_infos)
            .await
            .unwrap();
        let client =
            || -> Arc<dyn ClowderMintConnector> { Arc::new(MockClowderMintConnector::new()) };
        pocket
            .send_proofs(a.request_id, &k_infos, client(), test_swap_config())
            .await
            .expect("first prepared send payable");
        let second = pocket
            .send_proofs(b.request_id, &k_infos, client(), test_swap_config())
            .await;
        assert!(
            second.is_ok(),
            "second prepared send (wallet holds 4,4,16) not payable after paying the first: {:?}",
            second.err()
        );
    }

    #[tokio::test]
    async fn preparing_again_after_abandoning_a_preview_still_works() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8)]);
        let pdb = in_memory_pdb();
        for p in proofs {
            pdb.store_new(p).await.unwrap();
        }
        let pocket = pocket(pdb.clone(), Arc::new(MockMintMeltRepository::new()));
        pocket
            .prepare_send(Amount::from(8), &k_infos)
            .await
            .unwrap();
        let second = pocket.prepare_send(Amount::from(8), &k_infos).await;
        assert!(second.is_ok(), "second preview: {:?}", second.err());
    }
}
