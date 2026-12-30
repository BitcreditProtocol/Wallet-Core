use crate::{
    ClowderMintConnector,
    error::{Error, Result},
    wallet::types::SwapConfig,
};
use async_trait::async_trait;
use bcr_common::{
    cashu::{
        self, Amount, CurrencyUnit, ProofsMethods, amount::SplitTarget, nut00 as cdk00,
        nut01 as cdk01, nut07 as cdk07,
    },
    core::{maturity::is_matured, swap::wallet::prepare_swap},
    ecash::{self, KeySet, KeySetInfo},
    wire::{
        attestation as wire_attestation, common::ProtestOutcome, keys as wire_keys,
        swap as wire_swap,
    },
};
use bcr_wallet_core::{
    SendSync,
    types::{Seed, SendSummary},
};
use bcr_wallet_persistence::{PocketRepository, SwapCommitmentRecord};
use rand::seq::{IndexedRandom, SliceRandom};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

mod restore;
pub mod unit;
pub use restore::RestoreSummary;
#[cfg(test)]
pub mod test_utils;

/// trait that represents a single compartment in our wallet where we store proofs/tokens of the
/// same currency emitted by the same mint
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait PocketApi: SendSync {
    async fn balance(&self, keysets_info: &HashMap<ecash::Id, KeySetInfo>)
    -> Result<PocketBalance>;
    async fn receive_proofs(
        &self,
        client: Arc<dyn ClowderMintConnector>,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        proofs: Vec<cashu::Proof>,
        swap_config: SwapConfig,
    ) -> Result<(
        Amount,
        Vec<cashu::PublicKey>,
        Option<bitcoin::secp256k1::schnorr::Signature>,
    )>;
    async fn prepare_send(
        &self,
        amount: Amount,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    ) -> Result<SendSummary>;
    async fn send_proofs(
        &self,
        rid: Uuid,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
        swap_config: SwapConfig,
    ) -> Result<(HashMap<cashu::PublicKey, cashu::Proof>, Reservation)>;
    async fn restore_local_proofs(
        &self,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        client: Arc<dyn ClowderMintConnector>,
    ) -> Result<RestoreSummary>;
    async fn retain_migratable_proofs(
        &self,
        substitute: &HashSet<ecash::Id>,
    ) -> Result<Vec<cashu::PublicKey>>;
    async fn return_proofs_to_send_for_offline_payment(
        &self,
        rid: Uuid,
    ) -> Result<(Amount, HashMap<cashu::PublicKey, cashu::Proof>, Reservation)>;
    async fn swap_to_unlocked_substitute_proofs(
        &self,
        proofs: Vec<cashu::Proof>,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
        keysets: HashMap<ecash::Id, KeySet>,
        substitute_client: Arc<dyn ClowderMintConnector>,
        substitute_clowder_id: bitcoin::secp256k1::PublicKey,
        beta_provider: RandomBetaProvider,
        send_amount: Amount,
        swap_config: SwapConfig,
    ) -> Result<Vec<cashu::Proof>>;
    async fn dev_mode_detailed_balance(
        &self,
        keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    ) -> Result<HashMap<ecash::Id, (Option<u64>, Amount)>>;
    async fn delete(&self) -> Result<()>;
}

#[derive(Default, Debug, Clone)]
pub struct PocketBalance {
    pub debit: Amount,
    pub credit: Amount,
}

///////////////////////////////////////////// BetaProvider
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub(crate) trait BetaProvider: SendSync {
    async fn attest(
        &self,
        proofs: &[cdk00::Proof],
    ) -> Result<wire_attestation::IssuanceAttestation>;
    fn shuffled_clients(&self) -> Vec<Arc<dyn ClowderMintConnector>>;
    fn alpha_id(&self) -> bitcoin::secp256k1::PublicKey;
}

pub(crate) struct RandomBetaProvider {
    betas: Vec<Arc<dyn ClowderMintConnector>>,
    alpha_id: bitcoin::secp256k1::PublicKey,
}

impl RandomBetaProvider {
    pub fn new(
        betas: Vec<Arc<dyn ClowderMintConnector>>,
        alpha_id: bitcoin::secp256k1::PublicKey,
    ) -> Result<Self> {
        if betas.is_empty() {
            return Err(Error::NoBetas);
        }
        Ok(Self { betas, alpha_id })
    }
}

#[async_trait]
impl BetaProvider for RandomBetaProvider {
    async fn attest(
        &self,
        proofs: &[cdk00::Proof],
    ) -> Result<wire_attestation::IssuanceAttestation> {
        let max = self
            .betas
            .len()
            .min(crate::config::MAX_ATTESTATION_ATTEMPTS);

        let selected: Vec<_> = self.betas.sample(&mut rand::rng(), max).cloned().collect();

        let fingerprints = wire_attestation::project_to_fingerprints(proofs)?;
        let mut last_err = None;
        for beta in &selected {
            match fetch_attestation(beta.as_ref(), self.alpha_id, proofs).await {
                Ok(att) => {
                    match wire_attestation::authenticate_attestation_fingerprints(
                        &self.alpha_id,
                        &fingerprints,
                        &att,
                        |_| true,
                    ) {
                        Ok(()) => return Ok(att),
                        Err(e) => {
                            tracing::warn!("Beta returned invalid attestation: {e}");
                            last_err = Some(e.into());
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Beta attestation attempt failed: {e}");
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.expect("betas is non-empty, so at least one attempt was made"))
    }

    fn shuffled_clients(&self) -> Vec<Arc<dyn ClowderMintConnector>> {
        let mut clients = self.betas.clone();
        clients.shuffle(&mut rand::rng());
        clients
    }

    fn alpha_id(&self) -> bitcoin::secp256k1::PublicKey {
        self.alpha_id
    }
}

///////////////////////////////////////////// SendReference
#[derive(Debug, Clone)]
struct SendReference {
    target_amount: Amount,
    plan: SendPlan,
}

#[derive(Debug, Clone)]
enum SendPlan {
    Ready {
        proofs: Vec<cdk01::PublicKey>,
    },
    NeedSwap {
        inputs: Vec<cdk01::PublicKey>,
        target: Amount,
        estimated_fee: Amount,
        debit_first: bool,
    },
}

impl SendPlan {
    fn inputs(&self) -> &[cdk01::PublicKey] {
        match self {
            SendPlan::Ready { proofs } => proofs,
            SendPlan::NeedSwap { inputs, .. } => inputs,
        }
    }
}

///////////////////////////////////////////// Prepared
/// Most prepared operations of one kind that are held at once
pub(crate) const MAX_PREPARED: usize = 16;

/// Prepared operations of one kind by request id, the oldest dropped past `MAX_PREPARED`
pub(crate) struct Prepared<T>(Mutex<VecDeque<(Uuid, T)>>);

impl<T> Default for Prepared<T> {
    fn default() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }
}

impl<T> Prepared<T> {
    pub(crate) fn insert(&self, rid: Uuid, item: T) {
        let mut held = self.0.lock().unwrap();
        held.retain(|(id, _)| *id != rid);
        if held.len() >= MAX_PREPARED {
            held.pop_front();
        }
        held.push_back((rid, item));
    }

    pub(crate) fn take(&self, rid: Uuid) -> Option<T> {
        let mut held = self.0.lock().unwrap();
        let pos = held.iter().position(|(id, _)| *id == rid)?;
        held.remove(pos).map(|(_, item)| item)
    }

    pub(crate) fn retain(&self, keep: impl Fn(&T) -> bool) {
        self.0.lock().unwrap().retain(|(_, item)| keep(item));
    }

    pub(crate) fn collect<R>(&self, f: impl Fn(&T) -> R) -> Vec<R> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, item)| f(item))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

///////////////////////////////////////////// InFlight
#[derive(Default, Clone)]
pub(crate) struct InFlight(
    Arc<Mutex<HashMap<cdk01::PublicKey, usize>>>,
    Arc<Mutex<HashMap<AttemptKey, u32>>>,
);

impl InFlight {
    fn reservation(&self) -> Reservation {
        Reservation {
            in_flight: self.clone(),
            ys: Vec::new(),
        }
    }

    fn exclude<V>(&self, proofs: &mut HashMap<cdk01::PublicKey, V>) {
        let set = self.0.lock().unwrap();
        proofs.retain(|y, _| !set.contains_key(y));
    }
}

/// Proofs marked PendingSpent by an operation that is still running, released on drop
#[derive(Default)]
pub struct Reservation {
    in_flight: InFlight,
    ys: Vec<cdk01::PublicKey>,
}

impl Reservation {
    async fn reserve(
        &mut self,
        db: &dyn PocketRepository,
        ys: Vec<cdk01::PublicKey>,
    ) -> Result<Vec<cdk00::Proof>> {
        {
            let mut set = self.in_flight.0.lock().unwrap();
            for y in &ys {
                *set.entry(*y).or_default() += 1;
            }
        }
        self.ys.extend_from_slice(&ys);
        Ok(db.mark_as_pendingspent(ys).await?)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut set = self.in_flight.0.lock().unwrap();
        for y in &self.ys {
            if let Some(count) = set.get_mut(y) {
                *count -= 1;
                if *count == 0 {
                    set.remove(y);
                }
            }
        }
    }
}

///////////////////////////////////////////// exchange_key
pub(crate) fn exchange_key(seed: &Seed, proofs: &[cdk00::Proof]) -> Result<cdk01::SecretKey> {
    use bitcoin::hashes::{Hash, HashEngine, Hmac, HmacEngine, sha256::Hash as Sha256};
    let mut hashes: Vec<Sha256> = proofs
        .iter()
        .map(|p| Sha256::hash(&p.secret.to_bytes()))
        .collect();
    hashes.sort();
    let mut engine = HmacEngine::<Sha256>::new(seed);
    engine.input(b"offline-exchange");
    for hash in hashes {
        engine.input(hash.as_byte_array());
    }
    Ok(cdk01::SecretKey::from_slice(
        Hmac::from_engine(engine).as_byte_array(),
    )?)
}

///////////////////////////////////////////// Counters
type AttemptKey = (Vec<cdk01::PublicKey>, ecash::Id, Amount, SplitTarget);

struct Attempt {
    ledger: Arc<Mutex<HashMap<AttemptKey, u32>>>,
    inputs: Vec<cdk01::PublicKey>,
    held: Vec<(AttemptKey, u32)>,
}

pub(crate) struct Counters<'a> {
    db: &'a dyn PocketRepository,
    reserved: Vec<(ecash::Id, u32, u32)>,
    attempt: Option<Attempt>,
}

impl<'a> Counters<'a> {
    pub(crate) fn new(db: &'a dyn PocketRepository) -> Self {
        Self {
            db,
            reserved: Vec::new(),
            attempt: None,
        }
    }

    pub(crate) fn for_inputs(
        db: &'a dyn PocketRepository,
        in_flight: &InFlight,
        inputs: &[cdk00::Proof],
    ) -> Result<Self> {
        let mut inputs = inputs
            .iter()
            .map(|proof| proof.y())
            .collect::<std::result::Result<Vec<_>, _>>()?;
        inputs.sort();
        Ok(Self {
            attempt: Some(Attempt {
                ledger: in_flight.1.clone(),
                inputs,
                held: Vec::new(),
            }),
            ..Self::new(db)
        })
    }

    async fn premint_from_counter(
        &mut self,
        seed: &Seed,
        kid: ecash::Id,
        amount: Amount,
        target: &SplitTarget,
        keyset: &KeySet,
    ) -> Result<cdk00::PreMintSecrets> {
        let premint = self
            .reserve_premint(seed, kid, amount, target, keyset)
            .await;
        if premint.is_err() {
            self.release().await;
        }
        premint
    }

    async fn reserve_premint(
        &mut self,
        seed: &Seed,
        kid: ecash::Id,
        amount: Amount,
        target: &SplitTarget,
        keyset: &KeySet,
    ) -> Result<cdk00::PreMintSecrets> {
        let fee_and_amounts = bcr_wallet_core::util::to_fee_and_amounts(keyset);
        let n = amount.split_targeted(target, &fee_and_amounts)?.len() as u32;
        let start = match self.attempt.as_mut() {
            Some(attempt) => {
                let key = (attempt.inputs.clone(), kid, amount, target.clone());
                let known = attempt.ledger.lock().unwrap().remove(&key);
                let start = match known {
                    Some(start) => start,
                    None => self.db.reserve_counter(kid, n).await?,
                };
                attempt.held.push((key, start));
                start
            }
            None => self.db.reserve_counter(kid, n).await?,
        };
        self.reserved.push((kid, start, n));
        Ok(cdk00::PreMintSecrets::from_seed(
            kid.into(),
            start,
            seed,
            amount,
            target,
            &fee_and_amounts,
        )?)
    }

    fn remember(&self) {
        if let Some(attempt) = &self.attempt {
            let mut ledger = attempt.ledger.lock().unwrap();
            ledger.extend(attempt.held.iter().cloned());
        }
    }

    pub(crate) async fn mark_sent(&self) -> Result<()> {
        Ok(self
            .db
            .mark_reservations_sent(self.reserved.clone())
            .await?)
    }

    pub(crate) async fn keep(&self) -> Result<()> {
        Ok(self.db.clear_reservations(self.reserved.clone()).await?)
    }

    async fn release(&mut self) {
        for (kid, start, n) in std::mem::take(&mut self.reserved) {
            if let Err(e) = self.db.release_counter(kid, start, n).await {
                tracing::warn!("Failed to release counters {start}+{n} of {kid}: {e}");
            }
        }
    }
}

///////////////////////////////////////////// unblind_proofs
pub(crate) fn unblind_proofs(
    keyset: &KeySet,
    signatures: Vec<cdk00::BlindSignature>,
    premint: cdk00::PreMintSecrets,
) -> Vec<cdk00::Proof> {
    let mut proofs: Vec<cdk00::Proof> = Vec::new();
    if signatures.len() > premint.len() {
        tracing::error!(
            "signatures and premint len mismatch: {} > {}",
            signatures.len(),
            premint.len()
        )
    }
    for (signature, secret) in signatures.into_iter().zip(premint.iter()) {
        let kid = signature.keyset_id;
        let amount = signature.amount;
        // WARNING: due to a bug in `into_iter()` in cashu 0.13.1 we need to `iter()` and clone the secret
        // fixed in 0.14.0
        match bcr_common::core::signature::unblind_ecash_signature(
            keyset,
            secret.clone(),
            signature,
        ) {
            Ok(proof) => proofs.push(proof),
            Err(e) => {
                tracing::error!(
                    "unblind_ecash_signature failed: kid: {kid}, amount: {amount}, error: {e}",
                );
            }
        }
    }
    proofs
}

///////////////////////////////////////////// fetch_attestation
pub(crate) async fn fetch_attestation(
    beta_client: &dyn ClowderMintConnector,
    alpha_id: bitcoin::secp256k1::PublicKey,
    inputs: &[cdk00::Proof],
) -> Result<wire_attestation::IssuanceAttestation> {
    let fingerprints: Vec<_> = inputs
        .iter()
        .cloned()
        .map(wire_keys::ProofFingerprint::try_from)
        .collect::<std::result::Result<_, cashu::nut00::Error>>()?;
    let request = wire_attestation::IssuanceAttestationRequest {
        alpha_id,
        inputs: fingerprints,
    };
    beta_client.post_attest_issuance(request).await
}

///////////////////////////////////////////// commit_swap
/// Commit -> optionally store.
/// Returns the inputs to execute the swap with and the commitment signature.
pub(crate) async fn commit_swap(
    client: &dyn ClowderMintConnector,
    db: Option<&dyn PocketRepository>,
    inputs: Vec<cdk00::Proof>,
    outputs: Vec<cdk00::BlindedMessage>,
    swap_config: &SwapConfig,
    premints: HashMap<ecash::Id, cdk00::PreMintSecrets>,
    attestation: wire_attestation::IssuanceAttestation,
) -> Result<(Vec<cdk00::Proof>, bitcoin::secp256k1::schnorr::Signature)> {
    // Remove dleqs from same-mint swaps to not give up a blinding factor
    let inputs = crate::wallet::util::remove_dleq_from_proofs(inputs);
    let commit_result = client
        .post_swap_commitment(
            inputs.clone(),
            outputs,
            swap_config.expiry,
            swap_config.alpha_pk,
            attestation,
        )
        .await?;
    let commitment_sig = commit_result.commitment;
    tracing::debug!(
        "Swap committed: {commitment_sig} for {}s",
        swap_config.expiry.whole_seconds()
    );

    if let Some(db) = db {
        db.store_commitment(bcr_wallet_persistence::SwapCommitmentRecord {
            inputs: commit_result.inputs_ys,
            outputs: commit_result.outputs,
            expiry: commit_result.expiry,
            commitment: commitment_sig,
            ephemeral_secret: commit_result.ephemeral_secret,
            body_content: commit_result.body_content,
            wallet_key: commit_result.wallet_key,
            premints,
            input_proofs: inputs.clone(),
            transaction: swap_config.transaction.clone(),
        })
        .await?;
    }
    Ok((inputs, commitment_sig))
}

///////////////////////////////////////////// committed_swap
pub(crate) type SwapSignatures = (
    Vec<cdk00::BlindSignature>,
    HashMap<ecash::Id, cdk00::PreMintSecrets>,
);

/// Resume stored → or commit → optionally store → swap.
/// Returns the blind signatures from the swap response with the premints they unblind with,
/// and the commitment the caller deletes once it stored the unblinded proofs.
pub(crate) async fn committed_swap(
    client: &dyn ClowderMintConnector,
    db: Option<&dyn PocketRepository>,
    inputs: Vec<cdk00::Proof>,
    outputs: Vec<cdk00::BlindedMessage>,
    swap_config: &SwapConfig,
    premints: HashMap<ecash::Id, cdk00::PreMintSecrets>,
    attestation: wire_attestation::IssuanceAttestation,
    counters: &mut Counters<'_>,
) -> Result<(SwapSignatures, bitcoin::secp256k1::schnorr::Signature)> {
    if let Some(db) = db {
        let resumed = resume_stored(client, db, &inputs).await;
        if !matches!(resumed, Ok(None)) {
            counters.release().await;
        }
        if let Some(resumed) = resumed? {
            return Ok(resumed);
        }
    }
    counters.mark_sent().await?;
    let committed = commit_swap(
        client,
        db,
        inputs,
        outputs.clone(),
        swap_config,
        premints.clone(),
        attestation,
    )
    .await;
    match &committed {
        Ok(_) => counters.keep().await?,
        Err(e) if e.is_input_rejection() => counters.release().await,
        Err(_) => counters.remember(),
    }
    let (inputs, commitment_sig) = committed?;

    let signatures = client
        .post_swap_committed(inputs, outputs, commitment_sig)
        .await?;

    Ok(((signatures, premints), commitment_sig))
}

async fn resume_stored(
    client: &dyn ClowderMintConnector,
    db: &dyn PocketRepository,
    inputs: &[cdk00::Proof],
) -> Result<Option<(SwapSignatures, bitcoin::secp256k1::schnorr::Signature)>> {
    let Some(record) = stored_commitment(db, inputs).await? else {
        return Ok(None);
    };
    let commitment = record.commitment;
    if let Some(resumed) = resume_commitment(client, record, inputs.to_vec()).await? {
        return Ok(Some((resumed, commitment)));
    }
    db.delete_commitment(commitment).await?;
    Ok(None)
}

pub(crate) fn received(
    mut tx: bcr_wallet_core::types::Transaction,
    ys: Vec<cdk01::PublicKey>,
    cashed_in: Amount,
) -> bcr_wallet_core::types::Transaction {
    tx.fees.swap = tx.amount.checked_sub(cashed_in).unwrap_or(Amount::ZERO);
    tx.ys = ys;
    tx
}

pub(crate) async fn delete_swap_commitment(
    db: &dyn PocketRepository,
    commitment: bitcoin::secp256k1::schnorr::Signature,
) {
    if let Err(e) = db.delete_commitment(commitment).await {
        tracing::warn!("Failed to delete commitment after swap: {e}");
    }
}

async fn stored_commitment(
    db: &dyn PocketRepository,
    inputs: &[cdk00::Proof],
) -> Result<Option<SwapCommitmentRecord>> {
    let mut ys = HashSet::with_capacity(inputs.len());
    for input in inputs {
        ys.insert(input.y()?);
    }
    Ok(db.list_commitments().await?.into_iter().find(|record| {
        record.inputs.len() == ys.len() && record.inputs.iter().all(|y| ys.contains(y))
    }))
}

/// Replays the commitment with the given input proofs, else restores it; returns its unspent outputs.
/// `None` means the mint signed none of them.
pub(crate) async fn resume_commitment(
    client: &dyn ClowderMintConnector,
    record: SwapCommitmentRecord,
    proofs: Vec<cdk00::Proof>,
) -> Result<Option<SwapSignatures>> {
    let mut by_y = HashMap::with_capacity(proofs.len());
    for proof in proofs {
        by_y.insert(proof.y()?, proof);
    }
    let inputs: Vec<_> = record
        .inputs
        .iter()
        .filter_map(|y| by_y.remove(y))
        .collect();
    let mut replayed = None;
    if inputs.len() == record.inputs.len() {
        match client
            .post_swap_committed(
                crate::wallet::util::remove_dleq_from_proofs(inputs),
                record.outputs.clone(),
                record.commitment,
            )
            .await
        {
            Ok(signatures) if signatures.len() == record.outputs.len() => {
                replayed = Some(record.outputs.iter().cloned().zip(signatures).collect());
            }
            Ok(signatures) => {
                return Err(Error::Swap(format!(
                    "swap returned {} signatures for {} blinded messages",
                    signatures.len(),
                    record.outputs.len()
                )));
            }
            Err(
                e @ (Error::Mint(
                    bcr_common::client::mint::Error::ServiceUnavailable(_)
                    | bcr_common::client::mint::Error::Reqwest(_),
                )
                | Error::MintClientServiceUnavailable(_)
                | Error::ReqwestClient(_)),
            ) => return Err(e),
            Err(e) => tracing::warn!("Replaying commitment {} failed: {e}", record.commitment),
        }
    }

    let restored: Vec<_> = match replayed {
        Some(replayed) => replayed,
        None => {
            client
                .post_restore(cashu::RestoreRequest {
                    outputs: record.outputs.clone(),
                })
                .await?
        }
    };
    let mut by_output: HashMap<cdk01::PublicKey, (ecash::Id, cdk00::PreMint)> = record
        .premints
        .into_iter()
        .flat_map(|(kid, premint)| {
            premint
                .secrets
                .into_iter()
                .map(move |pm| (pm.blinded_message.blinded_secret, (kid, pm)))
        })
        .collect();
    let mut signed = Vec::with_capacity(restored.len());
    for (output, signature) in restored {
        let (kid, premint) = by_output
            .remove(&output.blinded_secret)
            .ok_or(Error::RestoreUnexpectedOutput)?;
        let y = cashu::dhke::hash_to_curve(premint.secret.as_bytes())?;
        signed.push((y, kid, premint, signature));
    }
    if signed.is_empty() {
        return Ok(None);
    }
    let states = client
        .post_check_state(cashu::CheckStateRequest {
            ys: signed.iter().map(|(y, ..)| *y).collect(),
        })
        .await?;
    let unspent: HashSet<cdk01::PublicKey> = states
        .into_iter()
        .filter(|state| state.state == cashu::State::Unspent)
        .map(|state| state.y)
        .collect();
    let mut signatures = Vec::with_capacity(unspent.len());
    let mut premints: HashMap<ecash::Id, cdk00::PreMintSecrets> = HashMap::new();
    for (_, kid, premint, signature) in signed.into_iter().filter(|(y, ..)| unspent.contains(y)) {
        premints
            .entry(kid)
            .or_insert_with(|| cdk00::PreMintSecrets::new(kid.into()))
            .secrets
            .push(premint);
        signatures.push(signature);
    }
    Ok(Some((signatures, premints)))
}

///////////////////////////////////////////// post_swap_protest
/// Sends a protest to `beta`'s clowder betas in random order until one gives a final answer
/// (`Resolved` or `Rabid`). Offline answers and failures move on to the next beta; when none is
/// final, the answer is `Offline` when any beta reached the alpha's side and found it offline, so a
/// dead beta cannot turn that into an error; with no offline answer the last failure is returned.
pub(crate) async fn protest_betas<T, F, Fut>(
    beta: &dyn BetaProvider,
    protest: F,
) -> Result<ProtestOutcome<T>>
where
    F: Fn(Arc<dyn ClowderMintConnector>) -> Fut,
    Fut: std::future::Future<Output = Result<ProtestOutcome<T>>>,
{
    let mut last_err = None;
    let mut offline = false;
    for client in beta.shuffled_clients() {
        match protest(client.clone()).await {
            Ok(ProtestOutcome::Offline) => {
                tracing::warn!("Protest at {} answered offline", client.mint_url());
                offline = true;
            }
            Ok(outcome) => return Ok(outcome),
            Err(e) => {
                tracing::warn!("Protest at {} failed: {e}", client.mint_url());
                last_err = Some(e);
            }
        }
    }
    match last_err {
        Some(e) if !offline => Err(e),
        _ => Ok(ProtestOutcome::Offline),
    }
}

/// Protest a committed swap of `proofs` at `beta`'s clowder betas. A `Resolved` answer counts only
/// when it unblinds, with `premints`, into every committed output; otherwise the next beta is asked.
pub(crate) async fn post_swap_protest(
    record: &bcr_wallet_persistence::SwapCommitmentRecord,
    proofs: Vec<cdk00::Proof>,
    premints: &HashMap<ecash::Id, cdk00::PreMintSecrets>,
    alpha: &dyn ClowderMintConnector,
    beta: &dyn BetaProvider,
) -> Result<ProtestOutcome<Vec<cdk00::Proof>>> {
    let ephemeral_keypair = bitcoin::secp256k1::Keypair::from_secret_key(
        bitcoin::secp256k1::SECP256K1,
        &record.ephemeral_secret,
    );
    let wallet_signature = sign_content_b64(&record.body_content, &ephemeral_keypair)?;
    let request = wire_swap::SwapProtestRequest {
        alpha_id: beta.alpha_id(),
        proofs: proofs
            .into_iter()
            .map(ecash::Proof::try_from)
            .collect::<ecash::Result<_>>()?,
        content: record.body_content.clone(),
        commitment: record.commitment,
        wallet_signature,
        blind_signatures: None,
    };
    let request = &request;
    protest_betas(beta, |client| async move {
        match client.post_protest_swap(request).await? {
            ProtestOutcome::Resolved(signatures) => {
                let signatures = signatures.into_iter().map(Into::into).collect();
                let keysets = fetch_keysets(alpha, premints.keys().copied()).await?;
                let proofs = unblind_by_keyset(premints, signatures, &keysets)?;
                Ok(ProtestOutcome::Resolved(proofs))
            }
            ProtestOutcome::Rabid => Ok(ProtestOutcome::Rabid),
            ProtestOutcome::Offline => Ok(ProtestOutcome::Offline),
        }
    })
    .await
}

pub(crate) async fn fetch_keysets(
    client: &(impl ClowderMintConnector + ?Sized),
    kids: impl IntoIterator<Item = ecash::Id>,
) -> Result<HashMap<ecash::Id, KeySet>> {
    let kids: HashSet<ecash::Id> = kids.into_iter().collect();
    let fetched = futures::future::try_join_all(
        kids.into_iter()
            .map(|kid| async move { Ok::<_, Error>((kid, client.get_mint_keyset(kid).await?)) }),
    )
    .await?;
    Ok(fetched.into_iter().collect())
}

///////////////////////////////////////////// unblind_by_keyset
/// Unblinds `signatures`, ordered as the blinded messages of `premints`. Each premint needs
/// one valid signature per blinded message: a partial answer would unblind only part of the
/// swap while the caller treats it as done, leaving the rest neither refundable nor protestable.
pub(crate) fn unblind_by_keyset(
    premints: &HashMap<ecash::Id, cdk00::PreMintSecrets>,
    signatures: Vec<cdk00::BlindSignature>,
    keysets: &HashMap<ecash::Id, KeySet>,
) -> Result<Vec<cdk00::Proof>> {
    let mut sigs_by_kid: HashMap<ecash::Id, Vec<cdk00::BlindSignature>> = HashMap::new();
    for signature in signatures {
        sigs_by_kid
            .entry(signature.keyset_id.into())
            .or_default()
            .push(signature);
    }
    let mut proofs = Vec::new();
    for (kid, sigs) in sigs_by_kid {
        let (Some(premint), Some(keyset)) = (premints.get(&kid), keysets.get(&kid)) else {
            return Err(Error::Swap(format!("swap signed unknown keyset {kid}")));
        };
        if sigs.len() != premint.len() {
            return Err(Error::Swap(format!(
                "swap returned {} signatures for {} blinded messages of keyset {kid}",
                sigs.len(),
                premint.len()
            )));
        }
        proofs.extend(unblind_proofs(keyset, sigs, premint.clone()));
    }
    let expected: usize = premints.values().map(|p| p.len()).sum();
    if proofs.len() != expected {
        return Err(Error::Swap(format!(
            "swap unblinded {} proofs for {expected} blinded messages",
            proofs.len()
        )));
    }
    Ok(proofs)
}

///////////////////////////////////////////// swap
async fn swap(
    output_unit: CurrencyUnit,
    inputs: Vec<cdk00::Proof>,
    premints: BTreeMap<ecash::Id, cdk00::PreMintSecrets>,
    counters: &mut Counters<'_>,
    keysets: HashMap<ecash::Id, KeySet>,
    client: Arc<dyn ClowderMintConnector>,
    db: &dyn PocketRepository,
    swap_config: SwapConfig,
    attestation: wire_attestation::IssuanceAttestation,
) -> Result<(Amount, bitcoin::secp256k1::schnorr::Signature)> {
    let total_input = inputs.total_amount()?;
    let input_len = inputs.len();
    let blinds: Vec<cdk00::BlindedMessage> = premints
        .values()
        .flat_map(|premint| premint.blinded_messages())
        .collect();

    let ((signatures, premints), commitment) = committed_swap(
        client.as_ref(),
        Some(db),
        inputs,
        blinds,
        &swap_config,
        premints.into_iter().collect(),
        attestation,
        counters,
    )
    .await?;

    let output_len = signatures.len();
    let total_output = sum_amounts(signatures.iter().map(|sig| sig.amount))?;
    tracing::debug!(
        "swap to {output_unit}: inputs: {input_len} {total_input}, outputs: {output_len} {total_output}",
    );
    let mut total_cashed_in = Amount::ZERO;
    for proof in unblind_by_keyset(&premints, signatures, &keysets)? {
        let amount = proof.amount;
        db.store_new(proof).await?;
        total_cashed_in += amount;
    }
    Ok((total_cashed_in, commitment))
}

///////////////////////////////////////////// swap_proofs_to_target
async fn swap_proofs_to_target(
    swap_proofs: Vec<cdk00::Proof>,
    keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    keysets: HashMap<ecash::Id, KeySet>,
    target_amount: Amount,
    debit_first: bool,
    seed: &Seed,
    db: &dyn PocketRepository,
    client: &Arc<dyn ClowderMintConnector>,
    swap_config: SwapConfig,
    beta: &dyn BetaProvider,
    in_flight: &InFlight,
) -> Result<HashMap<cdk01::PublicKey, cdk00::Proof>> {
    let swap_plan = payment_order(&swap_proofs, keysets_info, debit_first)?;
    tracing::debug!("Swapping Proof to Target {target_amount}, {swap_plan:?}");

    let attestation = beta.attest(&swap_proofs).await?;

    // prepare the premints
    let mut counters = Counters::for_inputs(db, in_flight, &swap_proofs)?;
    let mut premints: BTreeMap<ecash::Id, cdk00::PreMintSecrets> = BTreeMap::new();
    let mut remaining_payment = target_amount;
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
            .premint_from_counter(seed, kid, amount, &target, &keysets[&kid])
            .await?;
        premints.insert(kid, premint);
    }

    if remaining_payment != Amount::ZERO {
        counters.release().await;
        return Err(Error::Swap(format!(
            "swap plan cannot fund payment target {target_amount}, missing {remaining_payment}"
        )));
    }

    let blinds: Vec<cdk00::BlindedMessage> = premints
        .values()
        .flat_map(|premint| premint.blinded_messages())
        .collect();

    let ((signatures, mut premints), commitment) = committed_swap(
        client.as_ref(),
        Some(db),
        swap_proofs,
        blinds,
        &swap_config,
        premints.into_iter().collect(),
        attestation,
        &mut counters,
    )
    .await?;
    let mut on_target: HashMap<cdk01::PublicKey, cdk00::Proof> = HashMap::new();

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
            let y = db.store_new(proof.clone()).await?;
            if selected_amount_per_keyset + amount <= keyset_target_amount {
                selected_amount_per_keyset += amount;
                selected_amount += amount;
                on_target.insert(y, proof);
            }
        }

        if selected_amount_per_keyset != keyset_target_amount {
            return Err(Error::Swap(format!(
                "did not select exact payment proofs for keyset {kid}: {selected_amount_per_keyset} / {keyset_target_amount}"
            )));
        }
    }
    delete_swap_commitment(db, commitment).await;

    if selected_amount != target_amount {
        return Err(Error::Swap(format!(
            "did not select exact payment proofs for total amount: {selected_amount} / {target_amount}"
        )));
    }

    Ok(on_target)
}

///////////////////////////////////////////// collect_keyset_infos_from_proofs
fn collect_keyset_infos_from_proofs<'it, 'a>(
    proofs: impl Iterator<Item = &'it cdk00::Proof>,
    keysets_info: &'a HashMap<ecash::Id, KeySetInfo>,
) -> Result<HashMap<ecash::Id, &'a KeySetInfo>> {
    let kids = proofs.map(|p| p.keyset_id.into()).collect::<HashSet<_>>();
    let mut infos = HashMap::with_capacity(kids.len());
    for kid in kids {
        let info = keysets_info.get(&kid).ok_or(Error::UnknownKeysetId(kid))?;
        infos.insert(kid, info);
    }
    Ok(infos)
}

/// What a swap of `proofs` leaves per keyset, in the order the payment is taken from them.
pub(crate) fn payment_order(
    proofs: &[cdk00::Proof],
    keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    debit_first: bool,
) -> Result<Vec<(cashu::Id, Amount)>> {
    let kinfos: HashMap<cashu::Id, KeySetInfo> = keysets_info
        .iter()
        .map(|(id, info)| ((*id).into(), info.clone()))
        .collect();
    let now = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
    let mut order: Vec<_> = prepare_swap(proofs, &kinfos)?.into_iter().collect();
    order.sort_by_key(|(kid, _)| {
        let credit = debit_first && !is_matured(kinfos[kid].final_expiry, now);
        (credit, *kid)
    });
    Ok(order)
}

/// Takes up to `amount` from `remaining_payment` and returns what was taken.
pub(crate) fn take_payment_target(
    amount: Amount,
    remaining_payment: &mut Amount,
) -> Result<Amount> {
    let target = std::cmp::min(amount, *remaining_payment);
    *remaining_payment = remaining_payment.checked_sub(target).ok_or_else(|| {
        Error::Swap(format!(
            "payment target {target} exceeds remaining payment {remaining_payment}"
        ))
    })?;
    Ok(target)
}

pub(crate) fn balance_of<'p>(
    proofs: impl Iterator<Item = &'p cdk00::Proof> + Clone,
    keysets_info: &HashMap<ecash::Id, KeySetInfo>,
) -> Result<PocketBalance> {
    let infos = collect_keyset_infos_from_proofs(proofs.clone(), keysets_info)?;
    let start_of_today = time::OffsetDateTime::now_utc()
        .date()
        .midnight()
        .assume_utc()
        .unix_timestamp() as u64;
    let mut balance = PocketBalance::default();
    for proof in proofs {
        let is_credit = infos[&proof.keyset_id.into()]
            .final_expiry
            .is_some_and(|expiry| expiry >= start_of_today);
        let total = if is_credit {
            &mut balance.credit
        } else {
            &mut balance.debit
        };
        *total = add_amounts(*total, proof.amount)?;
    }
    Ok(balance)
}

///////////////////////////////////////////// sign_content_b64
/// Sign the preimage of a base64-encoded content string with a keypair.
/// Used for protest request wallet_signatures.
fn sign_content_b64(
    content_b64: &str,
    keypair: &bitcoin::secp256k1::Keypair,
) -> Result<bitcoin::secp256k1::schnorr::Signature> {
    use bitcoin::base64::{Engine, engine::general_purpose::STANDARD};
    use bitcoin::hashes::{Hash, sha256};
    let content_bytes = STANDARD
        .decode(content_b64)
        .map_err(|e| Error::MintingError(format!("invalid base64 content: {e}")))?;
    let digest = sha256::Hash::hash(&content_bytes);
    let msg = bitcoin::secp256k1::Message::from_digest(digest.to_byte_array());
    Ok(bitcoin::secp256k1::SECP256K1.sign_schnorr(&msg, keypair))
}

///////////////////////////////////////////// send_proofs
async fn send_proofs(
    plan: SendPlan,
    keysets_info: &HashMap<ecash::Id, KeySetInfo>,
    target_amount: Amount,
    seed: &Seed,
    db: &dyn PocketRepository,
    client: &Arc<dyn ClowderMintConnector>,
    swap_config: SwapConfig,
    beta: &dyn BetaProvider,
    in_flight: &InFlight,
) -> Result<(HashMap<cdk01::PublicKey, cdk00::Proof>, Reservation)> {
    let mut current_amount = Amount::ZERO;
    let mut sending_proofs: HashMap<cdk01::PublicKey, cdk00::Proof> = HashMap::new();
    let mut reservation = in_flight.reservation();

    match plan {
        SendPlan::Ready { proofs } => {
            let reserved = reservation.reserve(db, proofs.clone()).await?;
            for (y, proof) in proofs.into_iter().zip(reserved) {
                current_amount = add_amounts(current_amount, proof.amount)?;
                sending_proofs.insert(y, proof);
            }
        }
        SendPlan::NeedSwap {
            inputs,
            target,
            estimated_fee,
            debit_first,
        } => {
            tracing::debug!(
                "Send Proof for {target_amount} - swapping with target {target} and {estimated_fee} fee"
            );

            let swap_proofs = db.load_proofs(&inputs).await?;
            let keysets = fetch_keysets(
                client.as_ref(),
                swap_proofs.values().map(|p| p.keyset_id.into()),
            )
            .await?;

            let swap_proofs = reservation.reserve(db, inputs).await?;

            let swapped_to_target_proofs = swap_proofs_to_target(
                swap_proofs,
                keysets_info,
                keysets,
                target,
                debit_first,
                seed,
                db,
                client,
                swap_config,
                beta,
                in_flight,
            )
            .await?;

            let ys: Vec<cdk01::PublicKey> = swapped_to_target_proofs.keys().cloned().collect();
            reservation.reserve(db, ys).await?;
            for (y, proof) in swapped_to_target_proofs {
                current_amount = add_amounts(current_amount, proof.amount)?;
                sending_proofs.insert(y, proof);
            }
        }
    };

    if current_amount < target_amount {
        tracing::warn!("Send Proofs: Target was {target_amount}, sending only {current_amount}");
    }

    Ok((sending_proofs, reservation))
}

///////////////////////////////////////////// return proofs to send for offline payment
// WARN: This does not swap to target and is suited only for the current temporary offline pay by token flow
// This just sets the proofs to pending-spent and returns them
async fn return_proofs_to_send_for_offline_payment(
    plan: SendPlan,
    db: &dyn PocketRepository,
    in_flight: &InFlight,
) -> Result<(Amount, HashMap<cdk01::PublicKey, cdk00::Proof>, Reservation)> {
    let (ys, target) = match plan {
        SendPlan::Ready { proofs } => (proofs, None),
        SendPlan::NeedSwap { inputs, target, .. } => (inputs, Some(target)),
    };
    let mut reservation = in_flight.reservation();
    let reserved = reservation.reserve(db, ys.clone()).await?;
    let send_amount = match target {
        Some(target) => target,
        None => sum_amounts(reserved.iter().map(|p| p.amount))?,
    };
    let sending_proofs: HashMap<cdk01::PublicKey, cdk00::Proof> =
        ys.into_iter().zip(reserved).collect();

    Ok((send_amount, sending_proofs, reservation))
}

pub(crate) fn add_amounts(a: Amount, b: Amount) -> Result<Amount> {
    a.checked_add(b)
        .ok_or_else(|| Error::MintingError(format!("amounts {a} and {b} overflow")))
}

pub(crate) fn sum_amounts(amounts: impl IntoIterator<Item = Amount>) -> Result<Amount> {
    amounts.into_iter().try_fold(Amount::ZERO, add_amounts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{external::mint::MockClowderMintConnector, pocket::test_utils::tests::test_kinfos};
    use bcr_common::{cashu::Proof, core::signature, core_tests};
    use bcr_wallet_persistence::{MockPocketRepository, test_utils::tests::zero_seed};
    use mockall::predicate::*;

    #[test]
    fn checked_payment_target_takes_the_smaller_amount() {
        let mut remaining = Amount::from(10);
        assert_eq!(
            take_payment_target(Amount::from(4), &mut remaining).unwrap(),
            Amount::from(4)
        );
        assert_eq!(remaining, Amount::from(6));
        assert_eq!(
            take_payment_target(Amount::from(8), &mut remaining).unwrap(),
            Amount::from(6)
        );
        assert_eq!(remaining, Amount::ZERO);
    }

    #[test]
    fn checked_payment_target_exact_edge_and_zero() {
        let mut remaining = Amount::from(5);
        assert_eq!(
            take_payment_target(Amount::from(5), &mut remaining).unwrap(),
            Amount::from(5)
        );
        assert_eq!(remaining, Amount::ZERO);
        assert_eq!(
            take_payment_target(Amount::from(3), &mut remaining).unwrap(),
            Amount::ZERO
        );
        let mut remaining = Amount::from(5);
        assert_eq!(
            take_payment_target(Amount::ZERO, &mut remaining).unwrap(),
            Amount::ZERO
        );
        assert_eq!(remaining, Amount::from(5));
    }

    #[test]
    fn checked_payment_target_handles_u64_max() {
        let mut remaining = Amount::from(u64::MAX);
        assert_eq!(
            take_payment_target(Amount::from(u64::MAX), &mut remaining).unwrap(),
            Amount::from(u64::MAX)
        );
        assert_eq!(remaining, Amount::ZERO);
    }

    #[test]
    fn exchange_key_is_the_same_for_the_same_proofs_only() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs =
            core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8), Amount::from(16)]);
        let key = exchange_key(&zero_seed(), &proofs).unwrap();

        let reversed: Vec<_> = proofs.iter().rev().cloned().collect();
        assert_eq!(exchange_key(&zero_seed(), &reversed).unwrap(), key);
        assert_ne!(exchange_key(&zero_seed(), &proofs[..1]).unwrap(), key);
        assert_ne!(exchange_key(&[1u8; 64], &proofs).unwrap(), key);
    }

    #[tokio::test]
    async fn premint_from_counter_derives_at_reserved_start() {
        let (info, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let amount = Amount::from(8);

        let mut db = MockPocketRepository::new();
        db.expect_reserve_counter()
            .times(1)
            .with(eq(kid), eq(1))
            .returning(|_, _| Ok(3));

        let premint = Counters::new(&db)
            .premint_from_counter(&zero_seed(), kid, amount, &SplitTarget::None, &keyset)
            .await
            .unwrap();
        let expected = cdk00::PreMintSecrets::from_seed(
            kid.into(),
            3,
            &zero_seed(),
            amount,
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&keyset),
        )
        .unwrap();
        assert_eq!(premint.secrets(), expected.secrets());
    }

    #[tokio::test]
    async fn failed_attempt_hands_its_counters_to_one_retry() {
        let (info, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = info.id;
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let proofs = core_tests::generate_random_ecash_proofs(&mintkeyset, &[Amount::from(8)]);
        let db = bcr_wallet_persistence::test_utils::tests::in_memory_pocket_db(
            &bcr_wallet_persistence::test_utils::tests::wallet_id(),
            CurrencyUnit::Sat,
        );
        let in_flight = InFlight::default();
        let mut starts = Vec::new();
        for failed in [true, false, false] {
            let mut counters = Counters::for_inputs(&db, &in_flight, &proofs).unwrap();
            counters
                .premint_from_counter(
                    &zero_seed(),
                    kid,
                    Amount::from(8),
                    &SplitTarget::None,
                    &keyset,
                )
                .await
                .unwrap();
            starts.push(counters.reserved[0].1);
            if failed {
                counters.remember();
            }
        }
        assert_eq!(starts, [0, 0, 1]);
    }

    #[test]
    fn unblind_proofs() {
        let amounts = [Amount::from(8)];
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let premint = cdk00::PreMintSecrets::random(
            keyset.id.into(),
            amounts[0],
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&keyset),
        )
        .unwrap();
        assert!(premint.blinded_messages().len() == 1);
        let blind = premint.blinded_messages()[0].clone();
        let signature = signature::sign_ecash(&mintkeyset, &blind).unwrap();
        let proofs = super::unblind_proofs(&keyset, vec![signature], premint);
        assert_eq!(proofs.len(), 1);
        signature::verify_ecash_proof(&mintkeyset.into(), &proofs[0]).unwrap();
    }

    #[test]
    fn unblind_proofs_len_mismatch() {
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let premint = cdk00::PreMintSecrets::random(
            keyset.id.into(),
            Amount::from(8),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&keyset),
        )
        .unwrap();
        assert_eq!(premint.blinded_messages().len(), 1);
        let signatures = core_tests::generate_ecash_signatures(
            &mintkeyset,
            &[Amount::from(8), Amount::from(32)],
        );
        let proofs = super::unblind_proofs(&keyset, signatures, premint);
        assert_eq!(proofs.len(), 1);
    }

    #[test]
    fn unblind_by_keyset_rejects_signatures_misallocated_across_keysets() {
        let mut premints = HashMap::new();
        let mut keysets = HashMap::new();
        let mut mintkeysets = Vec::new();
        for amount in [3u64, 1] {
            let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
            let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
            let premint = cdk00::PreMintSecrets::random(
                keyset.id.into(),
                Amount::from(amount),
                &SplitTarget::None,
                &bcr_wallet_core::util::to_fee_and_amounts(&keyset),
            )
            .unwrap();
            premints.insert(keyset.id, premint);
            keysets.insert(keyset.id, keyset);
            mintkeysets.push(mintkeyset);
        }
        let all_from_first = core_tests::generate_ecash_signatures(
            &mintkeysets[0],
            &[Amount::from(1), Amount::from(2), Amount::from(1)],
        );
        assert!(super::unblind_by_keyset(&premints, all_from_first, &keysets).is_err());
    }

    #[test]
    fn unblind_proofs_amount_mismatch() {
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let premint = cdk00::PreMintSecrets::random(
            keyset.id.into(),
            Amount::from(40),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&keyset),
        )
        .unwrap();
        assert_eq!(premint.blinded_messages().len(), 2);
        let signatures = core_tests::generate_ecash_signatures(
            &mintkeyset,
            &[Amount::from(16), Amount::from(4)],
        );
        let proofs = super::unblind_proofs(&keyset, signatures, premint);
        assert_eq!(proofs.len(), 0);
    }

    #[test]
    fn unblind_proofs_kid_mismatch() {
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let kid2 = core_tests::generate_random_ecash_keyset().0.id;
        let premint = cdk00::PreMintSecrets::random(
            kid2.into(),
            Amount::from(16),
            &SplitTarget::None,
            &bcr_wallet_core::util::to_fee_and_amounts(&keyset),
        )
        .unwrap();
        assert_eq!(premint.blinded_messages().len(), 1);
        let signatures = core_tests::generate_ecash_signatures(&mintkeyset, &[Amount::from(16)]);
        let proofs = super::unblind_proofs(&keyset, signatures, premint);
        assert_eq!(proofs.len(), 0);
    }

    fn beta_provider_of(betas: Vec<MockClowderMintConnector>) -> RandomBetaProvider {
        let alpha_id = bitcoin::secp256k1::PublicKey::from_keypair(
            &bitcoin::secp256k1::Keypair::new_global(&mut bitcoin::secp256k1::rand::thread_rng()),
        );
        let betas = betas
            .into_iter()
            .map(|beta| Arc::new(beta) as Arc<dyn ClowderMintConnector>)
            .collect();
        RandomBetaProvider::new(betas, alpha_id).unwrap()
    }

    fn txid() -> bitcoin::Txid {
        use bitcoin::hashes::Hash as _;
        bitcoin::Txid::from_slice(&[7u8; 32]).unwrap()
    }

    async fn protest_melt_at(
        provider: &RandomBetaProvider,
    ) -> Result<ProtestOutcome<bitcoin::Txid>> {
        protest_betas(provider, |client| async move {
            client.post_protest_melt(&unused_melt_request()).await
        })
        .await
    }

    fn unused_melt_request() -> bcr_common::wire::melt::MeltProtestRequest {
        let signature = bitcoin::secp256k1::schnorr::Signature::from_slice(&[0xab; 64]).unwrap();
        bcr_common::wire::melt::MeltProtestRequest {
            alpha_id: bitcoin::secp256k1::PublicKey::from_keypair(
                &bitcoin::secp256k1::Keypair::new_global(
                    &mut bitcoin::secp256k1::rand::thread_rng(),
                ),
            ),
            quote_id: Uuid::new_v4(),
            content: String::new(),
            commitment: signature,
            wallet_signature: signature,
            inputs: None,
        }
    }

    fn melt_beta(
        answer: fn() -> Result<ProtestOutcome<bitcoin::Txid>>,
        times: std::ops::RangeInclusive<usize>,
    ) -> MockClowderMintConnector {
        let mut beta = MockClowderMintConnector::new();
        beta.expect_post_protest_melt()
            .times(times)
            .returning(move |_| answer());
        beta
    }

    #[tokio::test]
    async fn protest_tries_next_beta_until_a_final_answer() {
        for _ in 0..16 {
            let provider = beta_provider_of(vec![
                melt_beta(
                    || Err(Error::MintClientServiceUnavailable("down".into())),
                    0..=1,
                ),
                melt_beta(
                    || Err(Error::MintClientInternal("unknown alpha".into())),
                    0..=1,
                ),
                melt_beta(|| Ok(ProtestOutcome::Offline), 0..=1),
                melt_beta(|| Ok(ProtestOutcome::Resolved(txid())), 1..=1),
            ]);
            let outcome = protest_melt_at(&provider).await.unwrap();
            assert_eq!(outcome, ProtestOutcome::Resolved(txid()));
        }
    }

    #[tokio::test]
    async fn protest_offline_answer_outranks_a_failed_beta() {
        for _ in 0..16 {
            let provider = beta_provider_of(vec![
                melt_beta(
                    || Err(Error::MintClientServiceUnavailable("down".into())),
                    1..=1,
                ),
                melt_beta(|| Ok(ProtestOutcome::Offline), 1..=1),
                melt_beta(|| Ok(ProtestOutcome::Offline), 1..=1),
            ]);
            let outcome = protest_melt_at(&provider).await.unwrap();
            assert_eq!(outcome, ProtestOutcome::Offline);
        }
    }

    #[tokio::test]
    async fn fetch_attestation_sends_correct_fingerprints() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = [Amount::from(8), Amount::from(16)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);

        let alpha_id = bitcoin::secp256k1::PublicKey::from_keypair(
            &bitcoin::secp256k1::Keypair::new_global(&mut bitcoin::secp256k1::rand::thread_rng()),
        );

        let expected_ys: Vec<cashu::PublicKey> = proofs.iter().map(|p| p.y().unwrap()).collect();

        let mut beta_mock = MockClowderMintConnector::new();
        beta_mock
            .expect_post_attest_issuance()
            .times(1)
            .withf(move |req| {
                req.alpha_id == alpha_id
                    && req.inputs.len() == 2
                    && req
                        .inputs
                        .iter()
                        .map(|fp| cashu::PublicKey::from(fp.y))
                        .collect::<Vec<_>>()
                        == expected_ys
            })
            .returning(|_| Ok(crate::pocket::test_utils::tests::mock_attestation()));

        let result = super::fetch_attestation(&beta_mock, alpha_id, &proofs).await;
        assert!(result.is_ok());
    }

    use crate::pocket::test_utils::tests::{
        setup_commitment_mocks, test_beta_provider, test_swap_config,
    };

    #[tokio::test]
    async fn swap_proofs_to_target() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info);
        let amount = Amount::from(16);
        let target = Amount::from(13);
        let proof = core_tests::generate_random_ecash_proofs(&keyset, &[amount])[0].clone();
        let seed = zero_seed();
        let mut mockdb = MockPocketRepository::new();
        let mut mockclient = MockClowderMintConnector::new();
        mockdb
            .expect_reserve_counter()
            .times(1)
            .with(eq(keyset.id), eq(5))
            .returning(|_, _| Ok(0));
        let cloned_keyset = keyset.clone();
        setup_commitment_mocks(&mut mockclient, &mut mockdb);
        mockclient
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outp, _| {
                let amounts = outp.iter().map(|b| b.amount).collect::<Vec<_>>();
                let mock_signatures =
                    core_tests::generate_ecash_signatures(&cloned_keyset, &amounts);
                Ok(mock_signatures)
            });
        mockdb.expect_store_new().times(5).returning(|p| {
            let y = p.y().expect("Hash to curve should not fail");
            Ok(y)
        });

        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(mockclient);
        let beta = test_beta_provider();
        let mut keysets = HashMap::new();
        keysets.insert(keyset.id, bcr_wallet_core::util::to_keyset(&keyset, None));
        let proofs = super::swap_proofs_to_target(
            vec![proof],
            &k_infos,
            keysets,
            target,
            false,
            &seed,
            &mockdb,
            &arc_client,
            test_swap_config(),
            &beta,
            &InFlight::default(),
        )
        .await
        .unwrap();
        assert_eq!(proofs.len(), 3);
        let p: Vec<Proof> = proofs.values().cloned().collect();
        let total = p.total_amount().unwrap();
        assert_eq!(total, target);
    }

    #[tokio::test]
    async fn swap() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = [Amount::from(8), Amount::from(16)];
        let unit = CurrencyUnit::Sat;
        let inputs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        let premints = BTreeMap::from_iter([(
            info.id,
            cdk00::PreMintSecrets::random(
                info.id.into(),
                Amount::from(24),
                &SplitTarget::None,
                &bcr_wallet_core::util::to_fee_and_amounts(&bcr_wallet_core::util::to_keyset(
                    &keyset, None,
                )),
            )
            .unwrap(),
        )]);
        let keysets = HashMap::from([(info.id, bcr_wallet_core::util::to_keyset(&keyset, None))]);
        let mut mockclient = MockClowderMintConnector::new();
        let mut mockdb = MockPocketRepository::new();
        setup_commitment_mocks(&mut mockclient, &mut mockdb);
        mockclient
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outp, _| {
                let amounts = outp.iter().map(|b| b.amount).collect::<Vec<_>>();
                let signatures = core_tests::generate_ecash_signatures(&keyset, &amounts);
                Ok(signatures)
            });
        mockdb.expect_store_new().times(2).returning(|p| {
            let y = p.y().expect("Hash to curve should not fail");
            Ok(y)
        });

        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(mockclient);
        let (amount, commitment) = super::swap(
            unit,
            inputs,
            premints,
            &mut Counters::new(&mockdb),
            keysets,
            arc_client,
            &mockdb,
            test_swap_config(),
            crate::pocket::test_utils::tests::mock_attestation(),
        )
        .await
        .unwrap();
        assert_eq!(amount, Amount::from(24));
        delete_swap_commitment(&mockdb, commitment).await;
    }

    #[tokio::test]
    async fn send_proofs_ready() {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = [Amount::from(8), Amount::from(16)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        let ys = proofs.iter().map(|p| p.y().unwrap()).collect::<Vec<_>>();

        let proof_by_y = proofs
            .iter()
            .cloned()
            .map(|p| (p.y().unwrap(), p))
            .collect::<HashMap<_, _>>();

        let mut mockdb = MockPocketRepository::new();
        mockdb
            .expect_mark_as_pendingspent()
            .times(1)
            .returning(move |ys| Ok(ys.iter().map(|y| proof_by_y[y].clone()).collect()));

        let mockclient = MockClowderMintConnector::new();
        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(mockclient);
        let beta = test_beta_provider();

        let (sent, _) = super::send_proofs(
            SendPlan::Ready { proofs: ys },
            &HashMap::new(),
            Amount::from(24),
            &zero_seed(),
            &mockdb,
            &arc_client,
            test_swap_config(),
            &beta,
            &InFlight::default(),
        )
        .await
        .unwrap();

        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent.values()
                .cloned()
                .collect::<Vec<_>>()
                .total_amount()
                .unwrap(),
            Amount::from(24)
        );
    }

    #[tokio::test]
    async fn send_proofs_need_split_then_ready() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info.clone());

        let swap_proof =
            core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(16)])[0].clone();
        let swap_y = swap_proof.y().unwrap();
        let load_proofs = HashMap::from([(swap_proof.y().unwrap(), swap_proof.clone())]);

        let mut mockdb = MockPocketRepository::new();
        let mut mockclient = MockClowderMintConnector::new();

        mockdb
            .expect_reserve_counter()
            .times(1)
            .returning(|_, _| Ok(0));

        setup_commitment_mocks(&mut mockclient, &mut mockdb);

        let cloned_keyset_for_get = keyset.clone();
        mockclient
            .expect_get_mint_keyset()
            .times(1)
            .with(eq(info.id))
            .returning(move |_| {
                Ok(bcr_wallet_core::util::to_keyset(
                    &cloned_keyset_for_get,
                    None,
                ))
            });

        let cloned_keyset_for_sign = keyset.clone();
        mockclient
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outp, _| {
                let amounts = outp.iter().map(|b| b.amount).collect::<Vec<_>>();
                let signatures =
                    core_tests::generate_ecash_signatures(&cloned_keyset_for_sign, &amounts);
                Ok(signatures)
            });

        mockdb.expect_store_new().returning(|p| Ok(p.y().unwrap()));

        mockdb
            .expect_load_proofs()
            .times(1)
            .returning(move |_| Ok(load_proofs.clone()));

        mockdb
            .expect_mark_as_pendingspent()
            .returning(move |ys| Ok(ys.iter().map(|_| swap_proof.clone()).collect()));

        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(mockclient);

        let beta = test_beta_provider();
        let (sent, _) = super::send_proofs(
            SendPlan::NeedSwap {
                inputs: vec![swap_y],
                target: Amount::from(13),
                estimated_fee: Amount::from(0),
                debit_first: false,
            },
            &k_infos,
            Amount::from(13),
            &zero_seed(),
            &mockdb,
            &arc_client,
            test_swap_config(),
            &beta,
            &InFlight::default(),
        )
        .await
        .unwrap();

        assert_eq!(sent.len(), 3);
        assert_eq!(
            sent.values()
                .cloned()
                .collect::<Vec<_>>()
                .total_amount()
                .unwrap(),
            Amount::from(13)
        );
    }

    #[tokio::test]
    async fn send_proofs_need_split_then_ready_big_amounts() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info.clone());

        let amounts = [
            Amount::from(512),
            Amount::from(128),
            Amount::from(64),
            Amount::from(32),
            Amount::from(16),
            Amount::from(8),
            Amount::from(4),
            Amount::from(4),
            Amount::from(4),
            Amount::from(4),
            Amount::from(4),
            Amount::from(4),
            Amount::from(4),
            Amount::from(4), // extra over 788
        ];
        let swap_proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts).clone();
        let swap_ys = swap_proofs
            .iter()
            .map(|p| p.y().unwrap())
            .collect::<Vec<_>>();

        let proof_by_y = swap_proofs
            .iter()
            .cloned()
            .map(|p| (p.y().unwrap(), p))
            .collect::<HashMap<_, _>>();

        let mut mockdb = MockPocketRepository::new();
        let mut mockclient = MockClowderMintConnector::new();

        mockdb
            .expect_reserve_counter()
            .times(1)
            .returning(|_, _| Ok(0));

        setup_commitment_mocks(&mut mockclient, &mut mockdb);

        let cloned_keyset_for_get = keyset.clone();
        mockclient
            .expect_get_mint_keyset()
            .times(1)
            .with(eq(info.id))
            .returning(move |_| {
                Ok(bcr_wallet_core::util::to_keyset(
                    &cloned_keyset_for_get,
                    None,
                ))
            });

        let cloned_keyset_for_sign = keyset.clone();
        mockclient
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outp, _| {
                let amounts = outp.iter().map(|b| b.amount).collect::<Vec<_>>();
                let signatures =
                    core_tests::generate_ecash_signatures(&cloned_keyset_for_sign, &amounts);
                Ok(signatures)
            });

        mockdb.expect_store_new().returning(|p| Ok(p.y().unwrap()));

        let proofs_clone = proof_by_y.clone();
        mockdb
            .expect_load_proofs()
            .times(1)
            .returning(move |_| Ok(proofs_clone.clone()));

        mockdb.expect_mark_as_pendingspent().returning(move |ys| {
            Ok(ys
                .iter()
                .map(|y| {
                    swap_proofs
                        .iter()
                        .find(|p| p.y().unwrap() == *y)
                        .unwrap_or(&swap_proofs[0])
                        .clone()
                })
                .collect())
        });

        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(mockclient);

        let beta = test_beta_provider();
        let (sent, _) = super::send_proofs(
            SendPlan::NeedSwap {
                inputs: swap_ys,
                target: Amount::from(788),
                estimated_fee: Amount::from(0),
                debit_first: false,
            },
            &k_infos,
            Amount::from(788),
            &zero_seed(),
            &mockdb,
            &arc_client,
            test_swap_config(),
            &beta,
            &InFlight::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            sent.values()
                .cloned()
                .collect::<Vec<_>>()
                .total_amount()
                .unwrap(),
            Amount::from(788)
        );
    }

    #[tokio::test]
    async fn send_proofs_need_split_then_ready_fees() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let k_infos = test_kinfos(info.clone());

        let swap_proof =
            core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(16)])[0].clone();
        let swap_y = swap_proof.y().unwrap();
        let load_proofs = HashMap::from([(swap_proof.y().unwrap(), swap_proof.clone())]);

        let mut mockdb = MockPocketRepository::new();
        let mut mockclient = MockClowderMintConnector::new();

        mockdb
            .expect_reserve_counter()
            .times(1)
            .returning(|_, _| Ok(0));

        setup_commitment_mocks(&mut mockclient, &mut mockdb);

        let cloned_keyset_for_get = keyset.clone();
        mockclient
            .expect_get_mint_keyset()
            .times(1)
            .with(eq(info.id))
            .returning(move |_| {
                Ok(bcr_wallet_core::util::to_keyset(
                    &cloned_keyset_for_get,
                    None,
                ))
            });

        let cloned_keyset_for_sign = keyset.clone();
        mockclient
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outp, _| {
                let amounts = outp.iter().map(|b| b.amount).collect::<Vec<_>>();
                let signatures =
                    core_tests::generate_ecash_signatures(&cloned_keyset_for_sign, &amounts);
                Ok(signatures)
            });

        mockdb.expect_store_new().returning(|p| Ok(p.y().unwrap()));

        mockdb
            .expect_load_proofs()
            .times(1)
            .returning(move |_| Ok(load_proofs.clone()));

        mockdb
            .expect_mark_as_pendingspent()
            .returning(move |ys| Ok(ys.iter().map(|_| swap_proof.clone()).collect()));

        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(mockclient);
        let beta = test_beta_provider();

        let (sent, _) = super::send_proofs(
            SendPlan::NeedSwap {
                inputs: vec![swap_y],
                target: Amount::from(13),
                estimated_fee: Amount::from(1),
                debit_first: false,
            },
            &k_infos,
            Amount::from(13),
            &zero_seed(),
            &mockdb,
            &arc_client,
            test_swap_config(),
            &beta,
            &InFlight::default(),
        )
        .await
        .unwrap();

        assert_eq!(sent.len(), 3);
        assert_eq!(
            sent.values()
                .cloned()
                .collect::<Vec<_>>()
                .total_amount()
                .unwrap(),
            Amount::from(13)
        );
    }

    #[tokio::test]
    async fn send_proofs_need_split_multi_keys() {
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let (info_2, keyset_2) = core_tests::generate_random_ecash_keyset();
        let mut k_infos = test_kinfos(info.clone());
        k_infos.insert(info_2.id, KeySetInfo::from(info_2.clone()));

        let swap_proof =
            core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(16)])[0].clone();
        let swap_proof_ks_2 =
            core_tests::generate_random_ecash_proofs(&keyset_2, &[Amount::from(16)])[0].clone();
        let swap_y = swap_proof.y().unwrap();
        let swap_y_ks_2 = swap_proof_ks_2.y().unwrap();
        let load_proofs = HashMap::from([
            (swap_proof.y().unwrap(), swap_proof.clone()),
            (swap_proof_ks_2.y().unwrap(), swap_proof_ks_2.clone()),
        ]);

        let mut mockdb = MockPocketRepository::new();
        let mut mockclient = MockClowderMintConnector::new();

        mockdb
            .expect_reserve_counter()
            .times(2)
            .returning(|_, _| Ok(0));

        setup_commitment_mocks(&mut mockclient, &mut mockdb);

        let cloned_keyset_for_get = keyset.clone();
        mockclient
            .expect_get_mint_keyset()
            .times(1)
            .with(eq(info.id))
            .returning(move |_| {
                Ok(bcr_wallet_core::util::to_keyset(
                    &cloned_keyset_for_get,
                    None,
                ))
            });
        let cloned_keyset_for_get_2 = keyset_2.clone();
        mockclient
            .expect_get_mint_keyset()
            .times(1)
            .with(eq(info_2.id))
            .returning(move |_| {
                Ok(bcr_wallet_core::util::to_keyset(
                    &cloned_keyset_for_get_2,
                    None,
                ))
            });

        let ks_clone = keyset.clone();
        let ks_2_clone = keyset_2.clone();
        mockclient
            .expect_post_swap_committed()
            .times(1)
            .returning(move |_, outp, _| {
                let mut signatures = vec![];
                for o in outp {
                    let ks = if o.keyset_id == keyset.id.into() {
                        ks_clone.clone()
                    } else {
                        ks_2_clone.clone()
                    };
                    signatures.extend_from_slice(&core_tests::generate_ecash_signatures(
                        &ks,
                        &[o.amount],
                    ));
                }
                Ok(signatures)
            });

        mockdb.expect_store_new().returning(|p| Ok(p.y().unwrap()));

        mockdb
            .expect_load_proofs()
            .times(1)
            .returning(move |_| Ok(load_proofs.clone()));

        let marked = HashMap::from([
            (swap_y, swap_proof.clone()),
            (swap_y_ks_2, swap_proof_ks_2.clone()),
        ]);
        mockdb.expect_mark_as_pendingspent().returning(move |ys| {
            Ok(ys
                .iter()
                .map(|y| marked.get(y).unwrap_or(&swap_proof).clone())
                .collect())
        });

        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(mockclient);

        let beta = test_beta_provider();
        let (sent, _) = super::send_proofs(
            SendPlan::NeedSwap {
                inputs: vec![swap_y, swap_y_ks_2],
                target: Amount::from(23),
                estimated_fee: Amount::from(1),
                debit_first: false,
            },
            &k_infos,
            Amount::from(23),
            &zero_seed(),
            &mockdb,
            &arc_client,
            test_swap_config(),
            &beta,
            &InFlight::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            sent.values()
                .cloned()
                .collect::<Vec<_>>()
                .total_amount()
                .unwrap(),
            Amount::from(23)
        );
    }
}

#[cfg(test)]
mod prepared_tests {
    use super::*;

    #[test]
    fn prepared_keeps_entries_independent() {
        let store = Prepared::default();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        store.insert(a, 1);
        store.insert(b, 2);
        assert_eq!(store.take(b), Some(2));
        assert_eq!(store.take(b), None);
        assert_eq!(store.take(Uuid::new_v4()), None);
        assert_eq!(store.take(a), Some(1));
    }

    #[test]
    fn prepared_drops_oldest_past_cap() {
        let store = Prepared::default();
        let ids: Vec<Uuid> = (0..=MAX_PREPARED).map(|_| Uuid::new_v4()).collect();
        for (i, id) in ids.iter().enumerate() {
            store.insert(*id, i);
        }
        assert_eq!(store.len(), MAX_PREPARED);
        assert_eq!(store.take(ids[0]), None);
        assert_eq!(store.take(ids[1]), Some(1));
        assert_eq!(store.take(ids[MAX_PREPARED]), Some(MAX_PREPARED));
    }
}
