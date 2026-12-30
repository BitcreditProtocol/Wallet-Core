use crate::{
    ExchangeRecord, MigrationJournalEntry, MigrationJournalHeader, MigrationJournalRepository,
    MigrationJournalState, PocketRepository, SwapCommitmentRecord,
    error::{Error, Result},
    redb::transaction::StoredTransactionPayloadV2,
};
use async_trait::async_trait;
use bcr_common::wire::borsh::{
    deserialize_cashu_amount, deserialize_from_str, deserialize_optionproofdleq,
    deserialize_optionproofwitness, deserialize_vec_of_strs, deserialize_vecof_blindedmessage,
    serialize_as_str, serialize_cashu_amount, serialize_optionproofdleq,
    serialize_optionproofwitness, serialize_vec_of_strs, serialize_vecof_blindedmessage,
};
use bcr_common::{
    cashu::{
        self, CurrencyUnit, nut00 as cdk00, nut01 as cdk01, nut07 as cdk07, nut12 as cdk12,
        secret::Secret,
    },
    ecash,
};
use bcr_wallet_core::{
    borsh::{deserialize_premints, serialize_premints},
    crypto,
    types::{ForeignMintProof, ForeignMintProofReason},
};
use bitcoin::{
    hashes::{Hash as _, sha256},
    secp256k1,
};
use borsh::{BorshDeserialize, BorshSerialize};
use redb::{
    Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition, TableError,
    TableHandle,
};
use std::{
    collections::{BTreeSet, HashMap},
    str::FromStr,
    sync::Arc,
};
use tokio::task::spawn_blocking;

/// Foreign Mint Proof Key is a composite of the clowder_id and the proof y
const COMPRESSED_PUBLIC_KEY_LEN: usize = 33;
const FOREIGN_MINT_PROOF_KEY_LEN: usize = COMPRESSED_PUBLIC_KEY_LEN * 2;

type ForeignMintProofKey = [u8; FOREIGN_MINT_PROOF_KEY_LEN];

fn foreign_mint_proof_key(
    clowder_id: &secp256k1::PublicKey,
    y: &cdk01::PublicKey,
) -> ForeignMintProofKey {
    let mut key = [0u8; FOREIGN_MINT_PROOF_KEY_LEN];
    key[..COMPRESSED_PUBLIC_KEY_LEN].copy_from_slice(&clowder_id.serialize());
    key[COMPRESSED_PUBLIC_KEY_LEN..].copy_from_slice(y.to_bytes().as_slice());
    key
}

/// StoredForeignMintProof is a versioned, encrypted, borsh-serialized foreign mint proof
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum StoredForeignMintProof {
    V1(EncryptedForeignMintProofPayloadV1),
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct EncryptedForeignMintProofPayloadV1 {
    pub ciphertext: Vec<u8>,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredForeignMintProofPayloadV1 {
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    pub clowder_id: secp256k1::PublicKey,
    pub proof: StoredProofPayloadV1,
    pub reason: ForeignMintProofReasonV1,
}

impl From<ForeignMintProof> for StoredForeignMintProofPayloadV1 {
    fn from(value: ForeignMintProof) -> Self {
        Self {
            clowder_id: value.clowder_id,
            proof: value.proof.into(),
            reason: value.reason.into(),
        }
    }
}

impl From<StoredForeignMintProofPayloadV1> for ForeignMintProof {
    fn from(value: StoredForeignMintProofPayloadV1) -> Self {
        Self {
            clowder_id: value.clowder_id,
            proof: value.proof.into(),
            reason: value.reason.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, BorshSerialize, BorshDeserialize)]
pub enum ForeignMintProofReasonV1 {
    MintOffline,
    WalletOffline,
    ExchangeRefund {
        #[borsh(
            serialize_with = "serialize_as_str",
            deserialize_with = "deserialize_from_str"
        )]
        alpha_url: url::Url,
    },
}

impl From<ForeignMintProofReason> for ForeignMintProofReasonV1 {
    fn from(value: ForeignMintProofReason) -> Self {
        match value {
            ForeignMintProofReason::MintOffline => ForeignMintProofReasonV1::MintOffline,
            ForeignMintProofReason::WalletOffline => ForeignMintProofReasonV1::WalletOffline,
            ForeignMintProofReason::ExchangeRefund { alpha_url } => {
                ForeignMintProofReasonV1::ExchangeRefund { alpha_url }
            }
        }
    }
}

impl From<ForeignMintProofReasonV1> for ForeignMintProofReason {
    fn from(value: ForeignMintProofReasonV1) -> Self {
        match value {
            ForeignMintProofReasonV1::MintOffline => ForeignMintProofReason::MintOffline,
            ForeignMintProofReasonV1::WalletOffline => ForeignMintProofReason::WalletOffline,
            ForeignMintProofReasonV1::ExchangeRefund { alpha_url } => {
                ForeignMintProofReason::ExchangeRefund { alpha_url }
            }
        }
    }
}

pub(super) fn to_stored_foreign_mint_proof_v1(
    proof: ForeignMintProof,
    keys: bitcoin::secp256k1::Keypair,
) -> Result<StoredForeignMintProof> {
    let payload = StoredForeignMintProofPayloadV1::from(proof);
    let encoded = borsh::to_vec(&payload).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    let encrypted = crypto::encrypt_ecies(&encoded, &keys.public_key())?;
    Ok(StoredForeignMintProof::V1(
        EncryptedForeignMintProofPayloadV1 {
            ciphertext: encrypted,
        },
    ))
}

pub(super) fn from_stored_foreign_mint_proof_v1(
    proof: StoredForeignMintProof,
    keys: bitcoin::secp256k1::Keypair,
) -> Result<ForeignMintProof> {
    let StoredForeignMintProof::V1(encrypted_payload) = proof;
    let decrypted = crypto::decrypt_ecies(&encrypted_payload.ciphertext, &keys.secret_key())?;
    let decoded: StoredForeignMintProofPayloadV1 =
        borsh::from_slice(&decrypted).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    Ok(decoded.into())
}

/// StoredCommitment is a versioned, encrypted, borsh-serialized commitment
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum StoredCommitment {
    V1(EncryptedCommitmentPayloadV1),
    V2(EncryptedCommitmentPayloadV1),
    V3(EncryptedCommitmentPayloadV1),
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct EncryptedCommitmentPayloadV1 {
    pub ciphertext: Vec<u8>,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredCommitmentPayloadV1 {
    #[borsh(
        serialize_with = "serialize_vec_of_strs",
        deserialize_with = "deserialize_vec_of_strs"
    )]
    inputs: Vec<cashu::PublicKey>,
    #[borsh(
        serialize_with = "serialize_vecof_blindedmessage",
        deserialize_with = "deserialize_vecof_blindedmessage"
    )]
    outputs: Vec<cashu::BlindedMessage>,
    expiry: u64,
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    commitment: secp256k1::schnorr::Signature,
    ephemeral_secret: Vec<u8>,
    body_content: String,
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    wallet_key: cashu::PublicKey,
    #[borsh(
        serialize_with = "serialize_premints",
        deserialize_with = "deserialize_premints"
    )]
    premints: HashMap<ecash::Id, cdk00::PreMintSecrets>,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredCommitmentPayloadV2 {
    base: StoredCommitmentPayloadV1,
    input_proofs: Vec<StoredProofPayloadV1>,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredCommitmentPayloadV3 {
    base: StoredCommitmentPayloadV2,
    transaction: Option<StoredTransactionPayloadV2>,
}

impl std::convert::From<SwapCommitmentRecord> for StoredCommitmentPayloadV1 {
    fn from(record: SwapCommitmentRecord) -> Self {
        StoredCommitmentPayloadV1 {
            inputs: record.inputs,
            outputs: record.outputs,
            expiry: record.expiry,
            commitment: record.commitment,
            ephemeral_secret: record.ephemeral_secret.secret_bytes().to_vec(),
            body_content: record.body_content,
            wallet_key: record.wallet_key,
            premints: record.premints,
        }
    }
}

pub(super) fn to_stored_commitment_v1(
    record: SwapCommitmentRecord,
    keys: bitcoin::secp256k1::Keypair,
) -> Result<StoredCommitment> {
    let payload = StoredCommitmentPayloadV1::from(record);
    let encoded = borsh::to_vec(&payload).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    let encrypted = crypto::encrypt_ecies(&encoded, &keys.public_key())?;
    Ok(StoredCommitment::V1(EncryptedCommitmentPayloadV1 {
        ciphertext: encrypted,
    }))
}

pub(super) fn to_stored_commitment_v3(
    mut record: SwapCommitmentRecord,
    keys: bitcoin::secp256k1::Keypair,
) -> Result<StoredCommitment> {
    let input_proofs = std::mem::take(&mut record.input_proofs)
        .into_iter()
        .map(StoredProofPayloadV1::from)
        .collect();
    let transaction = record.transaction.take().map(Into::into);
    let payload = StoredCommitmentPayloadV3 {
        base: StoredCommitmentPayloadV2 {
            base: record.into(),
            input_proofs,
        },
        transaction,
    };
    let encoded = borsh::to_vec(&payload).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    let encrypted = crypto::encrypt_ecies(&encoded, &keys.public_key())?;
    Ok(StoredCommitment::V3(EncryptedCommitmentPayloadV1 {
        ciphertext: encrypted,
    }))
}

pub(super) fn from_stored_commitment(
    commitment: StoredCommitment,
    keys: bitcoin::secp256k1::Keypair,
) -> Result<SwapCommitmentRecord> {
    let (StoredCommitment::V1(encrypted_payload)
    | StoredCommitment::V2(encrypted_payload)
    | StoredCommitment::V3(encrypted_payload)) = &commitment;
    let decrypted = crypto::decrypt_ecies(&encrypted_payload.ciphertext, &keys.secret_key())?;
    let decode_err = |e: std::io::Error| Error::BorshSerialization(e.to_string());
    let (c, input_proofs, transaction) = match commitment {
        StoredCommitment::V1(_) => (
            borsh::from_slice(&decrypted).map_err(decode_err)?,
            Vec::new(),
            None,
        ),
        StoredCommitment::V2(_) => {
            let c: StoredCommitmentPayloadV2 = borsh::from_slice(&decrypted).map_err(decode_err)?;
            (c.base, c.input_proofs, None)
        }
        StoredCommitment::V3(_) => {
            let c: StoredCommitmentPayloadV3 = borsh::from_slice(&decrypted).map_err(decode_err)?;
            (c.base.base, c.base.input_proofs, c.transaction)
        }
    };

    let secret = secp256k1::SecretKey::from_slice(&c.ephemeral_secret)
        .map_err(|e| Error::Custom(format!("invalid ephemeral secret: {e}")))?;
    Ok(SwapCommitmentRecord {
        inputs: c.inputs,
        outputs: c.outputs,
        expiry: c.expiry,
        commitment: c.commitment,
        ephemeral_secret: secret,
        body_content: c.body_content,
        wallet_key: c.wallet_key,
        premints: c.premints,
        input_proofs: input_proofs.into_iter().map(cdk00::Proof::from).collect(),
        transaction: transaction.map(TryInto::try_into).transpose()?,
    })
}

/// StoredExchangeRecord is a versioned, encrypted, borsh-serialized intermint exchange record
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum StoredExchangeRecord {
    V1(EncryptedExchangeRecordPayloadV1),
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct EncryptedExchangeRecordPayloadV1 {
    pub ciphertext: Vec<u8>,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredExchangeRecordPayloadV1 {
    hash_lock: [u8; 32],
    refund_secret: Vec<u8>,
    alpha_inputs: Vec<StoredProofPayloadV1>,
    #[borsh(
        serialize_with = "serialize_premints",
        deserialize_with = "deserialize_premints"
    )]
    premints: HashMap<ecash::Id, cdk00::PreMintSecrets>,
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    alpha_url: url::Url,
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    alpha_clowder_id: secp256k1::PublicKey,
    locktime: u64,
    locked_proofs: Option<Vec<StoredProofPayloadV1>>,
}

pub(super) fn to_stored_exchange_record_v1(
    record: ExchangeRecord,
    keys: bitcoin::secp256k1::Keypair,
) -> Result<StoredExchangeRecord> {
    let payload = StoredExchangeRecordPayloadV1 {
        hash_lock: record.hash_lock.to_byte_array(),
        refund_secret: record.refund_secret.secret_bytes().to_vec(),
        alpha_inputs: record.alpha_inputs.into_iter().map(Into::into).collect(),
        premints: record.premints,
        alpha_url: record.alpha_url,
        alpha_clowder_id: record.alpha_clowder_id,
        locktime: record.locktime,
        locked_proofs: record
            .locked_proofs
            .map(|proofs| proofs.into_iter().map(Into::into).collect()),
    };
    let encoded = borsh::to_vec(&payload).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    let encrypted = crypto::encrypt_ecies(&encoded, &keys.public_key())?;
    Ok(StoredExchangeRecord::V1(EncryptedExchangeRecordPayloadV1 {
        ciphertext: encrypted,
    }))
}

pub(super) fn from_stored_exchange_record_v1(
    record: StoredExchangeRecord,
    keys: bitcoin::secp256k1::Keypair,
) -> Result<ExchangeRecord> {
    let StoredExchangeRecord::V1(encrypted_payload) = record;
    let decrypted = crypto::decrypt_ecies(&encrypted_payload.ciphertext, &keys.secret_key())?;
    let r: StoredExchangeRecordPayloadV1 =
        borsh::from_slice(&decrypted).map_err(|e| Error::BorshSerialization(e.to_string()))?;

    let refund_secret = secp256k1::SecretKey::from_slice(&r.refund_secret)
        .map_err(|e| Error::Custom(format!("invalid refund secret: {e}")))?;
    Ok(ExchangeRecord {
        hash_lock: sha256::Hash::from_byte_array(r.hash_lock),
        refund_secret,
        alpha_inputs: r.alpha_inputs.into_iter().map(Into::into).collect(),
        premints: r.premints,
        alpha_url: r.alpha_url,
        alpha_clowder_id: r.alpha_clowder_id,
        locktime: r.locktime,
        locked_proofs: r
            .locked_proofs
            .map(|proofs| proofs.into_iter().map(Into::into).collect()),
    })
}

/// StoredProof is a versioned, encrypted, borsh-serialized
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum StoredProof {
    V1(EncryptedProofPayloadV1),
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct EncryptedProofPayloadV1 {
    pub ciphertext: Vec<u8>,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredProofPayloadV1 {
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    y: cdk01::PublicKey,
    #[borsh(
        serialize_with = "serialize_cashu_amount",
        deserialize_with = "deserialize_cashu_amount"
    )]
    amount: bcr_common::cashu::Amount,
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    keyset_id: ecash::Id,
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    secret: Secret,
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    c: cdk01::PublicKey,
    #[borsh(
        serialize_with = "serialize_optionproofwitness",
        deserialize_with = "deserialize_optionproofwitness"
    )]
    witness: Option<cdk00::Witness>,
    #[borsh(
        serialize_with = "serialize_optionproofdleq",
        deserialize_with = "deserialize_optionproofdleq"
    )]
    dleq: Option<cdk12::ProofDleq>,
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    state: cdk07::State,
}

impl std::convert::From<cdk00::Proof> for StoredProofPayloadV1 {
    fn from(proof: cdk00::Proof) -> Self {
        let y = proof.y().expect("Hash to curve should not fail");
        StoredProofPayloadV1 {
            y,
            amount: proof.amount,
            keyset_id: proof.keyset_id.into(),
            secret: proof.secret,
            c: proof.c,
            witness: proof.witness,
            dleq: proof.dleq,
            state: cdk07::State::Unspent,
        }
    }
}

impl std::convert::From<StoredProofPayloadV1> for cdk00::Proof {
    fn from(entry: StoredProofPayloadV1) -> Self {
        cdk00::Proof {
            amount: entry.amount,
            keyset_id: entry.keyset_id.into(),
            secret: entry.secret,
            c: entry.c,
            witness: entry.witness,
            dleq: entry.dleq,
            p2pk_e: None,
        }
    }
}

pub(super) fn to_stored_proof_v1(
    proof: cdk00::Proof,
    state: Option<cdk07::State>,
    keys: bitcoin::secp256k1::Keypair,
) -> Result<StoredProof> {
    let mut payload = StoredProofPayloadV1::from(proof);
    if let Some(state) = state {
        payload.state = state;
    }
    let encoded = borsh::to_vec(&payload).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    let encrypted = crypto::encrypt_ecies(&encoded, &keys.public_key())?;
    Ok(StoredProof::V1(EncryptedProofPayloadV1 {
        ciphertext: encrypted,
    }))
}

pub(super) fn from_stored_proof_v1(
    proof: StoredProof,
    keys: bitcoin::secp256k1::Keypair,
) -> Result<(cdk00::Proof, cdk07::State)> {
    let StoredProof::V1(encrypted_payload) = proof;
    let decrypted = crypto::decrypt_ecies(&encrypted_payload.ciphertext, &keys.secret_key())?;
    let decoded: StoredProofPayloadV1 =
        borsh::from_slice(&decrypted).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    let state = decoded.state;
    Ok((decoded.into(), state))
}

/// StoredCounter is a versioned, borsh-serialized wallet counter
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum StoredCounter {
    V1(StoredCounterPayloadV1),
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredCounterPayloadV1 {
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    pub kid: ecash::Id,
    pub counter: u32,
}

/// StoredReleasedRange is a versioned, borsh-serialized counter range released below the counter
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum StoredReleasedRange {
    V1(StoredReleasedRangePayloadV1),
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredReleasedRangePayloadV1 {
    pub start: u32,
    pub n: u32,
}

/// StoredReservation is a versioned, borsh-serialized counter range reserved and not yet
/// covered by a stored commitment or released
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum StoredReservation {
    V1(StoredReservationPayloadV1),
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredReservationPayloadV1 {
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    pub kid: ecash::Id,
    pub start: u32,
    pub n: u32,
    pub sent: bool,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum StoredJournalEntry {
    V1(EncryptedJournalPayloadV1),
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct EncryptedJournalPayloadV1 {
    pub ciphertext: Vec<u8>,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredJournalHeaderPayloadV1 {
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    substitute_url: url::Url,
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    substitute_clowder_id: secp256k1::PublicKey,
    #[borsh(
        serialize_with = "serialize_as_str",
        deserialize_with = "deserialize_from_str"
    )]
    alpha_id: secp256k1::PublicKey,
    evidence_digest: [u8; 32],
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredJournalEntryPayloadV1 {
    header: StoredJournalHeaderPayloadV1,
    proof: StoredProofPayloadV1,
    exchange_key: [u8; 32],
    state: JournalStateV1,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum JournalStateV1 {
    Pending,
    Exchanged(Vec<StoredProofPayloadV1>),
    Swapped,
    Held,
    Reclaimed(u64),
}

impl From<MigrationJournalState> for JournalStateV1 {
    fn from(value: MigrationJournalState) -> Self {
        match value {
            MigrationJournalState::Pending => JournalStateV1::Pending,
            MigrationJournalState::Exchanged(proofs) => {
                JournalStateV1::Exchanged(proofs.into_iter().map(Into::into).collect())
            }
            MigrationJournalState::Swapped => JournalStateV1::Swapped,
            MigrationJournalState::Held => JournalStateV1::Held,
            MigrationJournalState::Reclaimed(amount) => JournalStateV1::Reclaimed(amount.into()),
        }
    }
}

impl From<JournalStateV1> for MigrationJournalState {
    fn from(value: JournalStateV1) -> Self {
        match value {
            JournalStateV1::Pending => MigrationJournalState::Pending,
            JournalStateV1::Exchanged(proofs) => {
                MigrationJournalState::Exchanged(proofs.into_iter().map(Into::into).collect())
            }
            JournalStateV1::Swapped => MigrationJournalState::Swapped,
            JournalStateV1::Held => MigrationJournalState::Held,
            JournalStateV1::Reclaimed(amount) => MigrationJournalState::Reclaimed(amount.into()),
        }
    }
}

impl From<MigrationJournalHeader> for StoredJournalHeaderPayloadV1 {
    fn from(value: MigrationJournalHeader) -> Self {
        Self {
            substitute_url: value.substitute_url,
            substitute_clowder_id: value.substitute_clowder_id,
            alpha_id: value.alpha_id,
            evidence_digest: value.evidence_digest,
        }
    }
}

impl From<StoredJournalHeaderPayloadV1> for MigrationJournalHeader {
    fn from(value: StoredJournalHeaderPayloadV1) -> Self {
        Self {
            substitute_url: value.substitute_url,
            substitute_clowder_id: value.substitute_clowder_id,
            alpha_id: value.alpha_id,
            evidence_digest: value.evidence_digest,
        }
    }
}

fn to_stored_journal_entry_v1(
    entry: MigrationJournalEntry,
    keys: bitcoin::secp256k1::Keypair,
) -> Result<Vec<u8>> {
    let payload = StoredJournalEntryPayloadV1 {
        header: entry.header.into(),
        proof: entry.proof.into(),
        exchange_key: entry.exchange_key.to_secret_bytes(),
        state: entry.state.into(),
    };
    let encoded = borsh::to_vec(&payload).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    let ciphertext = crypto::encrypt_ecies(&encoded, &keys.public_key())?;
    let stored = StoredJournalEntry::V1(EncryptedJournalPayloadV1 { ciphertext });
    borsh::to_vec(&stored).map_err(|e| Error::BorshSerialization(e.to_string()))
}

fn from_stored_journal_entry_v1(
    value: &[u8],
    keys: bitcoin::secp256k1::Keypair,
) -> Result<MigrationJournalEntry> {
    let StoredJournalEntry::V1(encrypted) =
        borsh::from_slice(value).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    let decrypted = crypto::decrypt_ecies(&encrypted.ciphertext, &keys.secret_key())?;
    let payload: StoredJournalEntryPayloadV1 =
        borsh::from_slice(&decrypted).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    Ok(MigrationJournalEntry {
        header: payload.header.into(),
        proof: payload.proof.into(),
        exchange_key: cashu::SecretKey::from_slice(&payload.exchange_key)?,
        state: payload.state.into(),
    })
}

///////////////////////////////////////////// PocketDB
const PROOF_STATES: [cdk07::State; 5] = [
    cdk07::State::Unspent,
    cdk07::State::Pending,
    cdk07::State::PendingSpent,
    cdk07::State::Reserved,
    cdk07::State::Spent,
];

pub struct PocketDB {
    db: Arc<Database>,
    proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    proof_index_table: TableDefinition<'static, &'static [u8], ()>,
    counter_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    commitment_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    foreign_mint_proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    exchange_record_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    migration_journal_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    released_counter_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    reservation_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    keys: bitcoin::secp256k1::Keypair,
}

impl PocketDB {
    const PROOF_BASE_DB_NAME: &'static str = "proofs";
    const PROOF_INDEX_BASE_DB_NAME: &'static str = "proof_index";
    const FOREIGN_MINT_PROOF_BASE_DB_NAME: &'static str = "foreign_mint_proofs";
    const COUNTER_BASE_DB_NAME: &'static str = "counters";
    const COMMITMENT_BASE_DB_NAME: &'static str = "commitments";
    const EXCHANGE_RECORD_BASE_DB_NAME: &'static str = "exchange_records";
    const MIGRATION_JOURNAL_BASE_DB_NAME: &'static str = "migration_journal";
    const RELEASED_COUNTER_BASE_DB_NAME: &'static str = "released_counters";
    const RESERVATION_BASE_DB_NAME: &'static str = "counter_reservations";

    pub fn proof_table_name(wallet_id: &str, unit: &CurrencyUnit) -> String {
        format!("{wallet_id}_{unit}_{}", Self::PROOF_BASE_DB_NAME)
    }

    pub fn proof_index_table_name(wallet_id: &str, unit: &CurrencyUnit) -> String {
        format!("{wallet_id}_{unit}_{}", Self::PROOF_INDEX_BASE_DB_NAME)
    }

    fn proof_index_tag(state: cdk07::State) -> u8 {
        match state {
            cdk07::State::Unspent => 0,
            cdk07::State::Pending => 1,
            cdk07::State::PendingSpent => 2,
            cdk07::State::Reserved => 3,
            cdk07::State::Spent => 4,
        }
    }

    pub(super) fn proof_index_key(state: cdk07::State, y: &cdk01::PublicKey) -> Vec<u8> {
        let mut key = vec![Self::proof_index_tag(state)];
        key.extend_from_slice(&y.to_bytes());
        key
    }

    fn set_proof_index(
        index: &mut redb::Table<'_, &'static [u8], ()>,
        y: &cdk01::PublicKey,
        state: Option<cdk07::State>,
    ) -> Result<()> {
        for old in PROOF_STATES {
            index.remove(Self::proof_index_key(old, y).as_slice())?;
        }
        if let Some(state) = state {
            index.insert(Self::proof_index_key(state, y).as_slice(), ())?;
        }
        Ok(())
    }

    pub fn counter_table_name(wallet_id: &str, unit: &CurrencyUnit) -> String {
        format!("{wallet_id}_{unit}_{}", Self::COUNTER_BASE_DB_NAME)
    }

    pub fn commitment_table_name(wallet_id: &str, unit: &CurrencyUnit) -> String {
        format!("{wallet_id}_{unit}_{}", Self::COMMITMENT_BASE_DB_NAME)
    }

    pub fn foreign_mint_proof_table_name(wallet_id: &str, unit: &CurrencyUnit) -> String {
        format!(
            "{wallet_id}_{unit}_{}",
            Self::FOREIGN_MINT_PROOF_BASE_DB_NAME
        )
    }

    pub fn exchange_record_table_name(wallet_id: &str, unit: &CurrencyUnit) -> String {
        format!("{wallet_id}_{unit}_{}", Self::EXCHANGE_RECORD_BASE_DB_NAME)
    }

    pub fn migration_journal_table_name(wallet_id: &str, unit: &CurrencyUnit) -> String {
        format!(
            "{wallet_id}_{unit}_{}",
            Self::MIGRATION_JOURNAL_BASE_DB_NAME
        )
    }

    pub fn released_counter_table_name(wallet_id: &str, unit: &CurrencyUnit) -> String {
        format!("{wallet_id}_{unit}_{}", Self::RELEASED_COUNTER_BASE_DB_NAME)
    }

    pub fn reservation_table_name(wallet_id: &str, unit: &CurrencyUnit) -> String {
        format!("{wallet_id}_{unit}_{}", Self::RESERVATION_BASE_DB_NAME)
    }

    pub fn stored_units(db: &Database, wallet_id: &str) -> Result<BTreeSet<CurrencyUnit>> {
        let prefix = format!("{wallet_id}_");
        let read_txn = db.begin_read()?;
        let mut units = BTreeSet::new();
        for table in read_txn.list_tables()? {
            let Some((Ok(unit), name)) = table
                .name()
                .strip_prefix(&prefix)
                .and_then(|scoped| scoped.split_once('_'))
                .map(|(unit, name)| (CurrencyUnit::from_str(unit), name))
            else {
                continue;
            };
            let holds_funds = [
                Self::PROOF_BASE_DB_NAME,
                Self::FOREIGN_MINT_PROOF_BASE_DB_NAME,
                Self::COMMITMENT_BASE_DB_NAME,
                Self::EXCHANGE_RECORD_BASE_DB_NAME,
                Self::MIGRATION_JOURNAL_BASE_DB_NAME,
            ]
            .contains(&name);
            if holds_funds
                && ecash::CurrencyUnit::try_from(unit.clone()).is_ok()
                && !read_txn.open_untyped_table(table)?.is_empty()?
            {
                units.insert(unit);
            }
        }
        Ok(units)
    }

    pub fn new(
        db: Arc<Database>,
        wallet_id: &str,
        unit: &CurrencyUnit,
        keys: bitcoin::secp256k1::Keypair,
    ) -> Result<Self> {
        // Leak once to get static string, because of dynamically generated table names
        let proof_name: &'static str =
            Box::leak(Self::proof_table_name(wallet_id, unit).into_boxed_str());
        let proof_index_name: &'static str =
            Box::leak(Self::proof_index_table_name(wallet_id, unit).into_boxed_str());
        let counter_name: &'static str =
            Box::leak(Self::counter_table_name(wallet_id, unit).into_boxed_str());
        let commitment_name: &'static str =
            Box::leak(Self::commitment_table_name(wallet_id, unit).into_boxed_str());
        let foreign_mint_proof_name: &'static str =
            Box::leak(Self::foreign_mint_proof_table_name(wallet_id, unit).into_boxed_str());
        let exchange_record_name: &'static str =
            Box::leak(Self::exchange_record_table_name(wallet_id, unit).into_boxed_str());
        let migration_journal_name: &'static str =
            Box::leak(Self::migration_journal_table_name(wallet_id, unit).into_boxed_str());
        let released_counter_name: &'static str =
            Box::leak(Self::released_counter_table_name(wallet_id, unit).into_boxed_str());
        let reservation_name: &'static str =
            Box::leak(Self::reservation_table_name(wallet_id, unit).into_boxed_str());

        let proof_table = TableDefinition::new(proof_name);
        let proof_index_table = TableDefinition::new(proof_index_name);
        let counter_table = TableDefinition::new(counter_name);
        let commitment_table = TableDefinition::new(commitment_name);
        let foreign_mint_proof_table = TableDefinition::new(foreign_mint_proof_name);
        let exchange_record_table = TableDefinition::new(exchange_record_name);
        let migration_journal_table = TableDefinition::new(migration_journal_name);
        let released_counter_table = TableDefinition::new(released_counter_name);
        let reservation_table = TableDefinition::new(reservation_name);

        Ok(Self {
            db,
            proof_table,
            proof_index_table,
            counter_table,
            commitment_table,
            foreign_mint_proof_table,
            exchange_record_table,
            migration_journal_table,
            released_counter_table,
            reservation_table,
            keys,
        })
    }

    fn store_new_sync(
        db: Arc<Database>,
        proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        index_table: TableDefinition<'static, &'static [u8], ()>,
        keys: bitcoin::secp256k1::Keypair,
        proof: cdk00::Proof,
    ) -> Result<cdk01::PublicKey> {
        let y = proof.y().expect("valid y");
        let entry = to_stored_proof_v1(proof, None, keys)?;

        let write_txn = db.begin_write()?;

        {
            let mut table = write_txn.open_table(proof_table)?;
            if table.get(y.to_bytes().as_slice())?.is_none() {
                let serialized =
                    borsh::to_vec(&entry).map_err(|e| Error::BorshSerialization(e.to_string()))?;
                table.insert(y.to_bytes().as_slice(), serialized)?;
                let mut index = write_txn.open_table(index_table)?;
                Self::set_proof_index(&mut index, &y, Some(cdk07::State::Unspent))?;
            }
        }

        write_txn.commit()?;
        Ok(y)
    }

    fn store_pendingspent_sync(
        db: Arc<Database>,
        proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        index_table: TableDefinition<'static, &'static [u8], ()>,
        keys: bitcoin::secp256k1::Keypair,
        proof: cdk00::Proof,
    ) -> Result<cdk01::PublicKey> {
        let y = proof.y().expect("valid y");
        let entry = to_stored_proof_v1(proof, Some(cdk07::State::PendingSpent), keys)?;

        let write_txn = db.begin_write()?;

        {
            let mut table = write_txn.open_table(proof_table)?;
            let serialized =
                borsh::to_vec(&entry).map_err(|e| Error::BorshSerialization(e.to_string()))?;

            table.insert(y.to_bytes().as_slice(), serialized)?;
            let mut index = write_txn.open_table(index_table)?;
            Self::set_proof_index(&mut index, &y, Some(cdk07::State::PendingSpent))?;
        }

        write_txn.commit()?;
        Ok(y)
    }

    fn load_proof_sync(
        db: Arc<Database>,
        proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
        y: cdk01::PublicKey,
    ) -> Result<Option<(cdk00::Proof, cdk07::State)>> {
        let read_txn = db.begin_read()?;

        match read_txn.open_table(proof_table) {
            Ok(table) => {
                let entry = table.get(y.to_bytes().as_slice())?;
                match entry {
                    Some(e) => {
                        let deserialized: StoredProof = borsh::from_slice(e.value().as_slice())
                            .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                        let (proof, state) = from_stored_proof_v1(deserialized, keys)?;
                        Ok(Some((proof, state)))
                    }
                    None => Ok(None),
                }
            }
            Err(TableError::TableDoesNotExist(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn load_proofs_sync(
        db: Arc<Database>,
        proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
        ys: Vec<cdk01::PublicKey>,
    ) -> Result<Vec<(cdk00::Proof, cdk07::State)>> {
        let read_txn = db.begin_read()?;
        match read_txn.open_table(proof_table) {
            Ok(table) => {
                let mut res = Vec::with_capacity(ys.len());
                for y in ys.iter() {
                    match table.get(y.to_bytes().as_slice())? {
                        Some(entry) => {
                            let deserialized: StoredProof =
                                borsh::from_slice(entry.value().as_slice())
                                    .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                            let (proof, state) = from_stored_proof_v1(deserialized, keys)?;
                            res.push((proof, state))
                        }
                        None => {
                            return Err(Error::ProofNotFound(y.to_owned()));
                        }
                    }
                }
                Ok(res)
            }
            Err(TableError::TableDoesNotExist(_)) => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    fn delete_proof_sync(
        db: Arc<Database>,
        proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        index_table: TableDefinition<'static, &'static [u8], ()>,
        keys: bitcoin::secp256k1::Keypair,
        y: cdk01::PublicKey,
    ) -> Result<Option<(cdk00::Proof, cdk07::State)>> {
        let write_txn = db.begin_write()?;

        let old = {
            let mut table = write_txn.open_table(proof_table)?;
            let mut index = write_txn.open_table(index_table)?;
            Self::set_proof_index(&mut index, &y, None)?;
            match table.remove(y.to_bytes().as_slice())? {
                Some(old) => {
                    let deserialized: StoredProof = borsh::from_slice(old.value().as_slice())
                        .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                    let (proof, state) = from_stored_proof_v1(deserialized, keys)?;
                    Some((proof, state))
                }
                None => None,
            }
        };

        write_txn.commit()?;
        Ok(old)
    }

    fn list_keys_sync(
        db: Arc<Database>,
        proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    ) -> Result<Vec<cdk01::PublicKey>> {
        let read_txn = db.begin_read()?;

        match read_txn.open_table(proof_table) {
            Ok(table) => {
                let mut res = Vec::new();
                for item in table.range::<&[u8]>(..)? {
                    let (k, _) = item?;
                    let y = cdk01::PublicKey::from_slice(k.value().to_vec().as_slice())?;
                    res.push(y);
                }
                Ok(res)
            }
            Err(TableError::TableDoesNotExist(_)) => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    fn list_sync(
        db: Arc<Database>,
        proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        index_table: TableDefinition<'static, &'static [u8], ()>,
        keys: bitcoin::secp256k1::Keypair,
        state: cdk07::State,
    ) -> Result<Vec<(cdk00::Proof, cdk07::State)>> {
        let read_txn = db.begin_read()?;

        let (index, table) = match (
            read_txn.open_table(index_table),
            read_txn.open_table(proof_table),
        ) {
            (Ok(index), Ok(table)) => (index, table),
            (Err(TableError::TableDoesNotExist(_)), _)
            | (_, Err(TableError::TableDoesNotExist(_))) => return Ok(vec![]),
            (Err(e), _) | (_, Err(e)) => return Err(e.into()),
        };
        let tag = Self::proof_index_tag(state);
        let mut res = Vec::new();
        for item in index.range::<&[u8]>([tag].as_slice()..[tag + 1].as_slice())? {
            let (key, _) = item?;
            let y = &key.value()[1..];
            let Some(entry) = table.get(y)? else {
                return Err(Error::ProofNotFound(cdk01::PublicKey::from_slice(y)?));
            };
            let deserialized: StoredProof = borsh::from_slice(entry.value().as_slice())
                .map_err(|e| Error::BorshSerialization(e.to_string()))?;
            res.push(from_stored_proof_v1(deserialized, keys)?);
        }
        Ok(res)
    }

    fn update_entry_state_sync(
        db: Arc<Database>,
        proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        index_table: TableDefinition<'static, &'static [u8], ()>,
        keys: bitcoin::secp256k1::Keypair,
        ys: &[cdk01::PublicKey],
        old_state_set: &[cdk07::State],
        new_state: cdk07::State,
    ) -> Result<Vec<cdk00::Proof>> {
        let write_txn = db.begin_write()?;
        let mut proofs = Vec::with_capacity(ys.len());
        {
            let mut table = write_txn.open_table(proof_table)?;
            let mut index = write_txn.open_table(index_table)?;
            for y in ys {
                let Some(old_value) = table.get(y.to_bytes().as_slice())?.map(|v| v.value()) else {
                    return Err(Error::ProofNotFound(*y));
                };
                let deserialized: StoredProof = borsh::from_slice(old_value.as_slice())
                    .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                let (proof, proof_state) = from_stored_proof_v1(deserialized, keys)?;

                if !old_state_set.contains(&proof_state) {
                    return Err(Error::InvalidProofState(*y));
                }

                let entry = to_stored_proof_v1(proof.clone(), Some(new_state), keys)?;
                let serialized =
                    borsh::to_vec(&entry).map_err(|e| Error::BorshSerialization(e.to_string()))?;

                table.insert(y.to_bytes().as_slice(), serialized)?;
                Self::set_proof_index(&mut index, y, Some(new_state))?;
                proofs.push(proof);
            }
        }

        write_txn.commit()?;
        Ok(proofs)
    }

    fn counter_in(
        table: &impl ReadableTable<&'static [u8], Vec<u8>>,
        kid: ecash::Id,
    ) -> Result<u32> {
        Ok(match table.get(kid.to_bytes().as_slice())? {
            Some(e) => {
                let StoredCounter::V1(stored) = borsh::from_slice(&e.value())
                    .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                stored.counter
            }
            None => 0,
        })
    }

    fn set_counter(
        table: &mut redb::Table<'_, &'static [u8], Vec<u8>>,
        kid: ecash::Id,
        counter: u32,
    ) -> Result<()> {
        let entry = StoredCounter::V1(StoredCounterPayloadV1 { kid, counter });
        let serialized =
            borsh::to_vec(&entry).map_err(|e| Error::BorshSerialization(e.to_string()))?;
        table.insert(kid.to_bytes().as_slice(), serialized)?;
        Ok(())
    }

    fn update_counter_sync(
        db: Arc<Database>,
        counter_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        kid: ecash::Id,
        next: impl FnOnce(u32) -> Result<u32>,
    ) -> Result<u32> {
        let write_txn = db.begin_write()?;
        let current = {
            let mut table = write_txn.open_table(counter_table)?;
            let current = Self::counter_in(&table, kid)?;
            Self::set_counter(&mut table, kid, next(current)?)?;
            current
        };
        write_txn.commit()?;
        Ok(current)
    }

    fn range_key(kid: ecash::Id, start: u32) -> Vec<u8> {
        let mut key = kid.to_bytes().to_vec();
        key.extend_from_slice(&start.to_be_bytes());
        key
    }

    fn released_range_ending_at(
        released: &impl ReadableTable<&'static [u8], Vec<u8>>,
        kid: ecash::Id,
        end: u32,
    ) -> Result<Option<u32>> {
        let lo = Self::range_key(kid, 0);
        let hi = Self::range_key(kid, end);
        let Some(entry) = released.range(lo.as_slice()..hi.as_slice())?.next_back() else {
            return Ok(None);
        };
        let StoredReleasedRange::V1(range) = borsh::from_slice(&entry?.1.value())
            .map_err(|e| Error::BorshSerialization(e.to_string()))?;
        Ok((range.start.checked_add(range.n) == Some(end)).then_some(range.start))
    }

    fn give_back(
        counters: &mut redb::Table<'_, &'static [u8], Vec<u8>>,
        released: &mut redb::Table<'_, &'static [u8], Vec<u8>>,
        kid: ecash::Id,
        start: u32,
        n: u32,
    ) -> Result<()> {
        let Some(end) = start.checked_add(n) else {
            return Ok(());
        };
        match end.cmp(&Self::counter_in(counters, kid)?) {
            std::cmp::Ordering::Greater => {}
            std::cmp::Ordering::Less => {
                let entry = StoredReleasedRange::V1(StoredReleasedRangePayloadV1 { start, n });
                let serialized =
                    borsh::to_vec(&entry).map_err(|e| Error::BorshSerialization(e.to_string()))?;
                released.insert(Self::range_key(kid, start).as_slice(), serialized)?;
            }
            std::cmp::Ordering::Equal => {
                let mut tip = start;
                while let Some(below) = Self::released_range_ending_at(released, kid, tip)? {
                    released.remove(Self::range_key(kid, below).as_slice())?;
                    tip = below;
                }
                Self::set_counter(counters, kid, tip)?;
            }
        }
        Ok(())
    }

    fn release_counter_sync(
        db: Arc<Database>,
        counter_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        released_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        reservation_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        kid: ecash::Id,
        start: u32,
        n: u32,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;
        {
            let mut counters = write_txn.open_table(counter_table)?;
            let mut released = write_txn.open_table(released_table)?;
            let mut reservations = write_txn.open_table(reservation_table)?;
            if reservations
                .remove(Self::range_key(kid, start).as_slice())?
                .is_some()
            {
                Self::give_back(&mut counters, &mut released, kid, start, n)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    fn reserve_counter_sync(
        db: Arc<Database>,
        counter_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        reservation_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        kid: ecash::Id,
        n: u32,
    ) -> Result<u32> {
        let write_txn = db.begin_write()?;
        let start = {
            let mut counters = write_txn.open_table(counter_table)?;
            let start = Self::counter_in(&counters, kid)?;
            // TODO (future): how do we handle this? we can switch seeds / switch keyset, but if we hit u32::Max, this fails
            let end = start.checked_add(n).ok_or(Error::CounterExhausted)?;
            Self::set_counter(&mut counters, kid, end)?;
            if n > 0 {
                let entry = StoredReservation::V1(StoredReservationPayloadV1 {
                    kid,
                    start,
                    n,
                    sent: false,
                });
                let serialized =
                    borsh::to_vec(&entry).map_err(|e| Error::BorshSerialization(e.to_string()))?;
                let mut reservations = write_txn.open_table(reservation_table)?;
                reservations.insert(Self::range_key(kid, start).as_slice(), serialized)?;
            }
            start
        };
        write_txn.commit()?;
        Ok(start)
    }

    fn clear_reservations_sync(
        db: Arc<Database>,
        reservation_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        ranges: &[(ecash::Id, u32, u32)],
    ) -> Result<()> {
        let write_txn = db.begin_write()?;
        {
            let mut reservations = write_txn.open_table(reservation_table)?;
            for &(kid, start, _) in ranges {
                reservations.remove(Self::range_key(kid, start).as_slice())?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    fn mark_reservations_sent_sync(
        db: Arc<Database>,
        reservation_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        ranges: &[(ecash::Id, u32, u32)],
    ) -> Result<()> {
        let write_txn = db.begin_write()?;
        {
            let mut reservations = write_txn.open_table(reservation_table)?;
            for &(kid, start, _) in ranges {
                let key = Self::range_key(kid, start);
                let Some(entry) = reservations.get(key.as_slice())?.map(|e| e.value()) else {
                    continue;
                };
                let StoredReservation::V1(mut held) = borsh::from_slice(&entry)
                    .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                held.sent = true;
                let serialized = borsh::to_vec(&StoredReservation::V1(held))
                    .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                reservations.insert(key.as_slice(), serialized)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    pub(super) fn release_leftover_reservations(&self) -> Result<()> {
        let (counter_table, released_table, reservation_table) = (
            self.counter_table,
            self.released_counter_table,
            self.reservation_table,
        );
        let write_txn = self.db.begin_write()?;
        {
            let mut counters = write_txn.open_table(counter_table)?;
            let mut released = write_txn.open_table(released_table)?;
            let mut reservations = write_txn.open_table(reservation_table)?;
            while let Some((_, entry)) = reservations.pop_first()? {
                let StoredReservation::V1(r) = borsh::from_slice(&entry.value())
                    .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                if !r.sent {
                    Self::give_back(&mut counters, &mut released, r.kid, r.start, r.n)?;
                }
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    fn store_commitment_sync(
        db: Arc<Database>,
        commitment_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        record: crate::SwapCommitmentRecord,
        keys: bitcoin::secp256k1::Keypair,
    ) -> Result<()> {
        let commitment = record.commitment;
        let entry = to_stored_commitment_v3(record, keys)?;
        let write_txn = db.begin_write()?;

        {
            let mut table = write_txn.open_table(commitment_table)?;
            let serialized =
                borsh::to_vec(&entry).map_err(|e| Error::BorshSerialization(e.to_string()))?;

            table.insert(commitment.serialize().as_slice(), serialized)?;
        }

        write_txn.commit()?;
        Ok(())
    }

    fn load_commitment_sync(
        db: Arc<Database>,
        commitment_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        commitment: secp256k1::schnorr::Signature,
        keys: bitcoin::secp256k1::Keypair,
    ) -> Result<SwapCommitmentRecord> {
        let read_txn = db.begin_read()?;

        match read_txn.open_table(commitment_table) {
            Ok(table) => {
                let entry = table.get(commitment.serialize().as_slice())?;
                match entry {
                    Some(e) => {
                        let deserialized: StoredCommitment =
                            borsh::from_slice(e.value().as_slice())
                                .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                        let record = from_stored_commitment(deserialized, keys)?;
                        Ok(record)
                    }
                    None => Err(Error::Custom(format!(
                        "commitment not found: {}",
                        commitment
                    ))),
                }
            }
            Err(TableError::TableDoesNotExist(_)) => Err(Error::Custom(format!(
                "commitment not found: {}",
                commitment
            ))),
            Err(e) => Err(e.into()),
        }
    }

    fn list_commitments_sync(
        db: Arc<Database>,
        commitment_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
    ) -> Result<Vec<SwapCommitmentRecord>> {
        let read_txn = db.begin_read()?;

        match read_txn.open_table(commitment_table) {
            Ok(table) => {
                let mut res = Vec::new();
                for (_, v) in table.range::<&[u8]>(..)?.flatten() {
                    let deserialized: StoredCommitment = borsh::from_slice(v.value().as_slice())
                        .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                    let record = from_stored_commitment(deserialized, keys)?;
                    res.push(record);
                }
                Ok(res)
            }
            Err(TableError::TableDoesNotExist(_)) => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    fn delete_commitment_sync(
        db: Arc<Database>,
        commitment_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        commitment: secp256k1::schnorr::Signature,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;

        {
            let mut table = write_txn.open_table(commitment_table)?;
            table.remove(commitment.serialize().as_slice())?;
        }

        write_txn.commit()?;
        Ok(())
    }

    fn store_foreign_mint_proof_sync(
        db: Arc<Database>,
        foreign_mint_proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
        foreign_mint_proof: ForeignMintProof,
    ) -> Result<cdk01::PublicKey> {
        let y = foreign_mint_proof.proof.y().expect("valid y");
        let key = foreign_mint_proof_key(&foreign_mint_proof.clowder_id, &y);
        let entry = to_stored_foreign_mint_proof_v1(foreign_mint_proof, keys)?;
        let write_txn = db.begin_write()?;

        {
            let mut table = write_txn.open_table(foreign_mint_proof_table)?;
            let serialized =
                borsh::to_vec(&entry).map_err(|e| Error::BorshSerialization(e.to_string()))?;
            table.insert(key.as_slice(), serialized)?;
        }

        write_txn.commit()?;
        Ok(y)
    }

    fn load_foreign_mint_proofs_sync(
        db: Arc<Database>,
        foreign_mint_proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
    ) -> Result<Vec<ForeignMintProof>> {
        let read_txn = db.begin_read()?;
        match read_txn.open_table(foreign_mint_proof_table) {
            Ok(table) => {
                let mut res = Vec::new();
                for item in table.range::<&[u8]>(..)? {
                    let (_, v) = item?;
                    let deserialized: StoredForeignMintProof =
                        borsh::from_slice(v.value().as_slice())
                            .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                    let fmp = from_stored_foreign_mint_proof_v1(deserialized, keys)?;
                    res.push(fmp)
                }
                Ok(res)
            }
            Err(TableError::TableDoesNotExist(_)) => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    fn delete_foreign_mint_proofs_sync(
        db: Arc<Database>,
        foreign_mint_proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        clowder_id: secp256k1::PublicKey,
        ys: Vec<cdk01::PublicKey>,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;

        {
            let mut table = write_txn.open_table(foreign_mint_proof_table)?;
            for y in ys.iter() {
                let key = foreign_mint_proof_key(&clowder_id, y);
                table.remove(key.as_slice())?;
            }
        }

        write_txn.commit()?;
        Ok(())
    }

    fn store_exchange_record_sync(
        db: Arc<Database>,
        exchange_record_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
        record: ExchangeRecord,
    ) -> Result<()> {
        let key = record.hash_lock.to_byte_array();
        let entry = to_stored_exchange_record_v1(record, keys)?;
        let write_txn = db.begin_write()?;

        {
            let mut table = write_txn.open_table(exchange_record_table)?;
            let serialized =
                borsh::to_vec(&entry).map_err(|e| Error::BorshSerialization(e.to_string()))?;
            table.insert(key.as_slice(), serialized)?;
        }

        write_txn.commit()?;
        Ok(())
    }

    fn list_exchange_records_sync(
        db: Arc<Database>,
        exchange_record_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
    ) -> Result<Vec<ExchangeRecord>> {
        let read_txn = db.begin_read()?;
        match read_txn.open_table(exchange_record_table) {
            Ok(table) => {
                let mut res = Vec::new();
                for item in table.range::<&[u8]>(..)? {
                    let (_, v) = item?;
                    let deserialized: StoredExchangeRecord =
                        borsh::from_slice(v.value().as_slice())
                            .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                    res.push(from_stored_exchange_record_v1(deserialized, keys)?);
                }
                Ok(res)
            }
            Err(TableError::TableDoesNotExist(_)) => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    fn delete_exchange_record_sync(
        db: Arc<Database>,
        exchange_record_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        hash_lock: sha256::Hash,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;

        {
            let mut table = write_txn.open_table(exchange_record_table)?;
            table.remove(hash_lock.to_byte_array().as_slice())?;
        }

        write_txn.commit()?;
        Ok(())
    }

    fn delete_repo(
        db: Arc<Database>,
        proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        proof_index_table: TableDefinition<'static, &'static [u8], ()>,
        commitment_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        counter_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        foreign_mint_proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        exchange_record_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        migration_journal_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        released_counter_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        reservation_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;

        {
            if write_txn.open_table(proof_table).is_ok() {
                write_txn.delete_table(proof_table)?;
            }

            if write_txn.open_table(proof_index_table).is_ok() {
                write_txn.delete_table(proof_index_table)?;
            }

            if write_txn.open_table(commitment_table).is_ok() {
                write_txn.delete_table(commitment_table)?;
            }

            if write_txn.open_table(counter_table).is_ok() {
                write_txn.delete_table(counter_table)?;
            }

            if write_txn.open_table(foreign_mint_proof_table).is_ok() {
                write_txn.delete_table(foreign_mint_proof_table)?;
            }

            if write_txn.open_table(exchange_record_table).is_ok() {
                write_txn.delete_table(exchange_record_table)?;
            }

            if write_txn.open_table(migration_journal_table).is_ok() {
                write_txn.delete_table(migration_journal_table)?;
            }

            if write_txn.open_table(released_counter_table).is_ok() {
                write_txn.delete_table(released_counter_table)?;
            }

            if write_txn.open_table(reservation_table).is_ok() {
                write_txn.delete_table(reservation_table)?;
            }
        }

        write_txn.commit()?;
        Ok(())
    }
}

#[async_trait]
impl PocketRepository for PocketDB {
    async fn store_new(&self, proof: cdk00::Proof) -> Result<cdk01::PublicKey> {
        let db_clone = self.db.clone();
        let table = self.proof_table;
        let index = self.proof_index_table;
        let keys = self.keys;
        spawn_blocking(move || Self::store_new_sync(db_clone, table, index, keys, proof)).await?
    }

    async fn store_pendingspent(&self, proof: cdk00::Proof) -> Result<cdk01::PublicKey> {
        let db_clone = self.db.clone();
        let table = self.proof_table;
        let index = self.proof_index_table;
        let keys = self.keys;
        spawn_blocking(move || Self::store_pendingspent_sync(db_clone, table, index, keys, proof))
            .await?
    }

    async fn load_proof(&self, y: cdk01::PublicKey) -> Result<(cdk00::Proof, cdk07::State)> {
        let db_clone = self.db.clone();
        let table = self.proof_table;
        let keys = self.keys;
        let res = spawn_blocking(move || Self::load_proof_sync(db_clone, table, keys, y)).await??;
        let (proof, state) = res.ok_or(Error::ProofNotFound(y))?;
        Ok((proof, state))
    }

    async fn load_proofs(
        &self,
        ys: &[cdk01::PublicKey],
    ) -> Result<HashMap<cdk01::PublicKey, cdk00::Proof>> {
        let db_clone = self.db.clone();
        let ys_clone = ys.to_owned();
        let table = self.proof_table;
        let keys = self.keys;
        let res = spawn_blocking(move || Self::load_proofs_sync(db_clone, table, keys, ys_clone))
            .await??;
        Ok(res
            .into_iter()
            .map(|(entry, _)| (entry.y().expect("valid y"), entry))
            .collect())
    }

    async fn delete_proof(
        &self,
        y: cdk01::PublicKey,
    ) -> Result<Option<(cdk00::Proof, cdk07::State)>> {
        let db_clone = self.db.clone();
        let table = self.proof_table;
        let index = self.proof_index_table;
        let keys = self.keys;
        let res = spawn_blocking(move || Self::delete_proof_sync(db_clone, table, index, keys, y))
            .await??;
        Ok(res)
    }

    async fn list_unspent(&self) -> Result<HashMap<cdk01::PublicKey, cdk00::Proof>> {
        let db_clone = self.db.clone();
        let table = self.proof_table;
        let index = self.proof_index_table;
        let keys = self.keys;
        let list = spawn_blocking(move || {
            Self::list_sync(db_clone, table, index, keys, cdk07::State::Unspent)
        })
        .await??;
        Ok(list
            .into_iter()
            .map(|(entry, _)| (entry.y().expect("valid y"), entry))
            .collect())
    }

    async fn list_spent(&self) -> Result<HashMap<cdk01::PublicKey, cdk00::Proof>> {
        let db_clone = self.db.clone();
        let table = self.proof_table;
        let index = self.proof_index_table;
        let keys = self.keys;
        let list = spawn_blocking(move || {
            Self::list_sync(db_clone, table, index, keys, cdk07::State::Spent)
        })
        .await??;
        Ok(list
            .into_iter()
            .map(|(entry, _)| (entry.y().expect("valid y"), entry))
            .collect())
    }

    async fn list_pending(&self) -> Result<HashMap<cdk01::PublicKey, cdk00::Proof>> {
        let db_clone = self.db.clone();
        let db_clone_two = self.db.clone();
        let table = self.proof_table;
        let index = self.proof_index_table;
        let keys = self.keys;
        let pending: HashMap<cdk01::PublicKey, cdk00::Proof> = spawn_blocking(move || {
            Self::list_sync(db_clone, table, index, keys, cdk07::State::Pending)
        })
        .await??
        .into_iter()
        .map(|(entry, _)| (entry.y().expect("valid y"), entry))
        .collect();
        let mut pending_spent: HashMap<cdk01::PublicKey, cdk00::Proof> =
            spawn_blocking(move || {
                Self::list_sync(db_clone_two, table, index, keys, cdk07::State::PendingSpent)
            })
            .await??
            .into_iter()
            .map(|(entry, _)| (entry.y().expect("valid y"), entry))
            .collect();

        pending_spent.extend(pending);
        Ok(pending_spent)
    }

    async fn list_reserved(&self) -> Result<HashMap<cdk01::PublicKey, cdk00::Proof>> {
        let db_clone = self.db.clone();
        let table = self.proof_table;
        let index = self.proof_index_table;
        let keys = self.keys;
        let list = spawn_blocking(move || {
            Self::list_sync(db_clone, table, index, keys, cdk07::State::Reserved)
        })
        .await??;
        Ok(list
            .into_iter()
            .map(|(entry, _)| (entry.y().expect("valid y"), entry))
            .collect())
    }

    async fn list_all(&self) -> Result<Vec<cdk01::PublicKey>> {
        let db_clone = self.db.clone();
        let table = self.proof_table;
        spawn_blocking(move || Self::list_keys_sync(db_clone, table)).await?
    }

    async fn mark_as_pendingspent(&self, ys: Vec<cdk01::PublicKey>) -> Result<Vec<cdk00::Proof>> {
        let db_clone = self.db.clone();
        let table = self.proof_table;
        let index = self.proof_index_table;
        let keys = self.keys;
        spawn_blocking(move || {
            Self::update_entry_state_sync(
                db_clone,
                table,
                index,
                keys,
                &ys,
                &[cdk07::State::Unspent],
                cdk07::State::PendingSpent,
            )
        })
        .await?
    }

    async fn mark_pending_as_spent(&self, y: cdk01::PublicKey) -> Result<cdk00::Proof> {
        let db_clone = self.db.clone();
        let table = self.proof_table;
        let index = self.proof_index_table;
        let keys = self.keys;
        let mut proofs = spawn_blocking(move || {
            Self::update_entry_state_sync(
                db_clone,
                table,
                index,
                keys,
                &[y],
                &[cdk07::State::Pending, cdk07::State::PendingSpent],
                cdk07::State::Spent,
            )
        })
        .await??;
        Ok(proofs.remove(0))
    }

    async fn revert_pendingspent_to_unspent(&self, y: cdk01::PublicKey) -> Result<cdk00::Proof> {
        let db_clone = self.db.clone();
        let table = self.proof_table;
        let index = self.proof_index_table;
        let keys = self.keys;
        let mut proofs = spawn_blocking(move || {
            Self::update_entry_state_sync(
                db_clone,
                table,
                index,
                keys,
                &[y],
                &[cdk07::State::PendingSpent],
                cdk07::State::Unspent,
            )
        })
        .await??;
        Ok(proofs.remove(0))
    }

    async fn reserve_counter(&self, kid: ecash::Id, n: u32) -> Result<u32> {
        let db_clone = self.db.clone();
        let counter_table = self.counter_table;
        let reservation_table = self.reservation_table;
        spawn_blocking(move || {
            Self::reserve_counter_sync(db_clone, counter_table, reservation_table, kid, n)
        })
        .await?
    }

    async fn advance_counter_to(&self, kid: ecash::Id, at_least: u32) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.counter_table;
        spawn_blocking(move || {
            Self::update_counter_sync(db_clone, table, kid, |counter| Ok(counter.max(at_least)))
        })
        .await??;
        Ok(())
    }

    async fn release_counter(&self, kid: ecash::Id, start: u32, n: u32) -> Result<()> {
        let db_clone = self.db.clone();
        let counter_table = self.counter_table;
        let released_table = self.released_counter_table;
        let reservation_table = self.reservation_table;
        spawn_blocking(move || {
            Self::release_counter_sync(
                db_clone,
                counter_table,
                released_table,
                reservation_table,
                kid,
                start,
                n,
            )
        })
        .await?
    }

    async fn clear_reservations(&self, ranges: Vec<(ecash::Id, u32, u32)>) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.reservation_table;
        spawn_blocking(move || Self::clear_reservations_sync(db_clone, table, &ranges)).await?
    }

    async fn mark_reservations_sent(&self, ranges: Vec<(ecash::Id, u32, u32)>) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.reservation_table;
        spawn_blocking(move || Self::mark_reservations_sent_sync(db_clone, table, &ranges)).await?
    }

    async fn store_commitment(&self, record: crate::SwapCommitmentRecord) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.commitment_table;
        let keys = self.keys;
        spawn_blocking(move || Self::store_commitment_sync(db_clone, table, record, keys)).await?
    }

    async fn load_commitment(
        &self,
        commitment: secp256k1::schnorr::Signature,
    ) -> Result<SwapCommitmentRecord> {
        let db_clone = self.db.clone();
        let table = self.commitment_table;
        let keys = self.keys;
        spawn_blocking(move || Self::load_commitment_sync(db_clone, table, commitment, keys))
            .await?
    }

    async fn delete_commitment(&self, commitment: secp256k1::schnorr::Signature) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.commitment_table;
        spawn_blocking(move || Self::delete_commitment_sync(db_clone, table, commitment)).await?
    }

    async fn list_commitments(&self) -> Result<Vec<SwapCommitmentRecord>> {
        let db_clone = self.db.clone();
        let table = self.commitment_table;
        let keys = self.keys;
        spawn_blocking(move || Self::list_commitments_sync(db_clone, table, keys)).await?
    }

    async fn delete_repo(&self) -> Result<()> {
        let db_clone = self.db.clone();
        let proof_table = self.proof_table;
        let proof_index_table = self.proof_index_table;
        let commitment_table = self.commitment_table;
        let counter_table = self.counter_table;
        let foreign_mint_proof_table = self.foreign_mint_proof_table;
        let exchange_record_table = self.exchange_record_table;
        let migration_journal_table = self.migration_journal_table;
        let released_counter_table = self.released_counter_table;
        let reservation_table = self.reservation_table;
        spawn_blocking(move || {
            Self::delete_repo(
                db_clone,
                proof_table,
                proof_index_table,
                commitment_table,
                counter_table,
                foreign_mint_proof_table,
                exchange_record_table,
                migration_journal_table,
                released_counter_table,
                reservation_table,
            )
        })
        .await?
    }

    async fn store_foreign_mint_proof(
        &self,
        foreign_mint_proof: ForeignMintProof,
    ) -> Result<cdk01::PublicKey> {
        let db_clone = self.db.clone();
        let table = self.foreign_mint_proof_table;
        let keys = self.keys;
        let y = spawn_blocking(move || {
            Self::store_foreign_mint_proof_sync(db_clone, table, keys, foreign_mint_proof)
        })
        .await??;
        Ok(y)
    }

    async fn load_foreign_mint_proofs(&self) -> Result<Vec<ForeignMintProof>> {
        let db_clone = self.db.clone();
        let table = self.foreign_mint_proof_table;
        let keys = self.keys;
        let res =
            spawn_blocking(move || Self::load_foreign_mint_proofs_sync(db_clone, table, keys))
                .await??;
        Ok(res)
    }

    async fn delete_foreign_mint_proofs(
        &self,
        clowder_id: secp256k1::PublicKey,
        ys: Vec<cdk01::PublicKey>,
    ) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.foreign_mint_proof_table;
        spawn_blocking(move || {
            Self::delete_foreign_mint_proofs_sync(db_clone, table, clowder_id, ys)
        })
        .await??;
        Ok(())
    }

    async fn store_exchange_record(&self, record: ExchangeRecord) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.exchange_record_table;
        let keys = self.keys;
        spawn_blocking(move || Self::store_exchange_record_sync(db_clone, table, keys, record))
            .await?
    }

    async fn list_exchange_records(&self) -> Result<Vec<ExchangeRecord>> {
        let db_clone = self.db.clone();
        let table = self.exchange_record_table;
        let keys = self.keys;
        spawn_blocking(move || Self::list_exchange_records_sync(db_clone, table, keys)).await?
    }

    async fn delete_exchange_record(&self, hash_lock: sha256::Hash) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.exchange_record_table;
        spawn_blocking(move || Self::delete_exchange_record_sync(db_clone, table, hash_lock))
            .await?
    }
}

impl PocketDB {
    fn put_journal_sync(
        db: Arc<Database>,
        proof_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        index_table: TableDefinition<'static, &'static [u8], ()>,
        journal_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
        header: MigrationJournalHeader,
        entries: Vec<(cdk01::PublicKey, cashu::SecretKey)>,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;
        {
            let mut proofs = write_txn.open_table(proof_table)?;
            let mut index = write_txn.open_table(index_table)?;
            let mut journal = write_txn.open_table(journal_table)?;
            for (y, exchange_key) in entries {
                let key = y.to_bytes();
                if journal.get(key.as_slice())?.is_some() {
                    return Err(Error::ProofAlreadyJournaled(y));
                }
                let Some(stored) = proofs.remove(key.as_slice())?.map(|v| v.value()) else {
                    return Err(Error::ProofNotFound(y));
                };
                Self::set_proof_index(&mut index, &y, None)?;
                let deserialized: StoredProof = borsh::from_slice(&stored)
                    .map_err(|e| Error::BorshSerialization(e.to_string()))?;
                let (proof, proof_state) = from_stored_proof_v1(deserialized, keys)?;
                let state = match proof_state {
                    cdk07::State::Unspent => MigrationJournalState::Pending,
                    cdk07::State::PendingSpent => MigrationJournalState::Held,
                    _ => return Err(Error::InvalidProofState(y)),
                };
                let entry = MigrationJournalEntry {
                    header: header.clone(),
                    proof,
                    exchange_key,
                    state,
                };
                journal.insert(key.as_slice(), to_stored_journal_entry_v1(entry, keys)?)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    fn update_journal_sync(
        db: Arc<Database>,
        journal_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
        ys: Vec<cdk01::PublicKey>,
        state: MigrationJournalState,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;
        {
            let mut journal = write_txn.open_table(journal_table)?;
            for y in ys {
                let key = y.to_bytes();
                let Some(stored) = journal.get(key.as_slice())?.map(|v| v.value()) else {
                    return Err(Error::MigrationJournalEntryNotFound(y));
                };
                let mut entry = from_stored_journal_entry_v1(&stored, keys)?;
                entry.state = state.clone();
                journal.insert(key.as_slice(), to_stored_journal_entry_v1(entry, keys)?)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    fn rehead_journal_sync(
        db: Arc<Database>,
        journal_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
        old: MigrationJournalHeader,
        new: MigrationJournalHeader,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;
        {
            let mut journal = write_txn.open_table(journal_table)?;
            let mut moved = Vec::new();
            for item in journal.range::<&[u8]>(..)? {
                let (k, v) = item?;
                let entry = from_stored_journal_entry_v1(&v.value(), keys)?;
                if entry.header == old {
                    moved.push((k.value().to_vec(), entry));
                }
            }
            for (key, mut entry) in moved {
                entry.header = new.clone();
                journal.insert(key.as_slice(), to_stored_journal_entry_v1(entry, keys)?)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    fn load_journal_sync(
        db: Arc<Database>,
        journal_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
    ) -> Result<HashMap<cdk01::PublicKey, MigrationJournalEntry>> {
        let read_txn = db.begin_read()?;
        let journal = match read_txn.open_table(journal_table) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(HashMap::new()),
            Err(e) => return Err(e.into()),
        };
        let mut entries = HashMap::new();
        for item in journal.range::<&[u8]>(..)? {
            let (k, v) = item?;
            let y = cdk01::PublicKey::from_slice(k.value())?;
            entries.insert(y, from_stored_journal_entry_v1(&v.value(), keys)?);
        }
        Ok(entries)
    }

    fn prune_swapped_journal_sync(
        db: Arc<Database>,
        journal_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;
        {
            let mut journal = write_txn.open_table(journal_table)?;
            let mut swapped = Vec::new();
            for item in journal.range::<&[u8]>(..)? {
                let (k, v) = item?;
                if from_stored_journal_entry_v1(&v.value(), keys)?.state
                    == MigrationJournalState::Swapped
                {
                    swapped.push(k.value().to_vec());
                }
            }
            for key in swapped {
                journal.remove(key.as_slice())?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }
}

#[async_trait]
impl MigrationJournalRepository for PocketDB {
    async fn put(
        &self,
        header: MigrationJournalHeader,
        entries: Vec<(cdk01::PublicKey, cashu::SecretKey)>,
    ) -> Result<()> {
        let db_clone = self.db.clone();
        let proof_table = self.proof_table;
        let index_table = self.proof_index_table;
        let journal_table = self.migration_journal_table;
        let keys = self.keys;
        spawn_blocking(move || {
            Self::put_journal_sync(
                db_clone,
                proof_table,
                index_table,
                journal_table,
                keys,
                header,
                entries,
            )
        })
        .await?
    }

    async fn update(&self, ys: Vec<cdk01::PublicKey>, state: MigrationJournalState) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.migration_journal_table;
        let keys = self.keys;
        spawn_blocking(move || Self::update_journal_sync(db_clone, table, keys, ys, state)).await?
    }

    async fn rehead(&self, old: MigrationJournalHeader, new: MigrationJournalHeader) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.migration_journal_table;
        let keys = self.keys;
        spawn_blocking(move || Self::rehead_journal_sync(db_clone, table, keys, old, new)).await?
    }

    async fn load(&self) -> Result<HashMap<cdk01::PublicKey, MigrationJournalEntry>> {
        let db_clone = self.db.clone();
        let table = self.migration_journal_table;
        let keys = self.keys;
        spawn_blocking(move || Self::load_journal_sync(db_clone, table, keys)).await?
    }

    async fn prune_swapped(&self) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.migration_journal_table;
        let keys = self.keys;
        spawn_blocking(move || Self::prune_swapped_journal_sync(db_clone, table, keys)).await?
    }
}

#[cfg(test)]
mod tests {
    use crate::error::Error;
    use crate::test_utils::tests::{in_memory_pocket_db as get_db, wallet_id};

    use super::*;
    use bcr_common::{
        cashu::{self, Amount},
        core_tests,
    };
    fn test_proof() -> cdk00::Proof {
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = [Amount::from(16u64)];
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &amounts);
        proofs[0].clone()
    }

    #[tokio::test]
    async fn exchange_record_is_encrypted_and_overwritten_by_hash_lock() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let alpha_clowder_id = secp256k1::PublicKey::from_secret_key(
            secp256k1::SECP256K1,
            &secp256k1::SecretKey::new(&mut secp256k1::rand::thread_rng()),
        );
        let hash_lock = sha256::Hash::hash(b"exchange record");
        let mut record = ExchangeRecord {
            hash_lock,
            refund_secret: secp256k1::SecretKey::new(&mut secp256k1::rand::thread_rng()),
            alpha_inputs: core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8u64)]),
            premints: HashMap::new(),
            alpha_url: url::Url::parse("https://alpha.test").unwrap(),
            alpha_clowder_id,
            locktime: 1_234,
            locked_proofs: None,
        };
        repo.store_exchange_record(record.clone()).await.unwrap();
        record.locked_proofs = Some(record.alpha_inputs.clone());
        repo.store_exchange_record(record.clone()).await.unwrap();

        let read_txn = repo.db.begin_read().unwrap();
        let table = read_txn.open_table(repo.exchange_record_table).unwrap();
        let raw = table
            .get(hash_lock.to_byte_array().as_slice())
            .unwrap()
            .unwrap()
            .value();
        let secret = record.refund_secret.secret_bytes();
        assert!(!raw.windows(secret.len()).any(|w| w == secret));

        let loaded = repo.list_exchange_records().await.unwrap();
        assert_eq!(loaded.len(), 1);
        let loaded = &loaded[0];
        assert_eq!(loaded.hash_lock, hash_lock);
        assert_eq!(loaded.refund_secret, record.refund_secret);
        assert_eq!(loaded.alpha_inputs, record.alpha_inputs);
        assert_eq!(loaded.locked_proofs, record.locked_proofs);
        assert_eq!(loaded.alpha_url, record.alpha_url);
        assert_eq!(loaded.alpha_clowder_id, record.alpha_clowder_id);
        assert_eq!(loaded.locktime, record.locktime);

        repo.delete_exchange_record(hash_lock).await.unwrap();
        assert!(repo.list_exchange_records().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_store_load_unspent() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);

        let proof = test_proof();
        let y = repo
            .store_new(proof.clone())
            .await
            .expect("store_new works");

        let (loaded, state) = repo.load_proof(y).await.expect("load_proof works");
        assert_eq!(state, cdk07::State::Unspent);
        assert_eq!(loaded, proof);

        let unspent = repo.list_unspent().await.expect("list_unspent works");
        assert!(unspent.contains_key(&y));
    }

    #[tokio::test]
    async fn test_store_load_pendingspent() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);

        let proof = test_proof();
        let y = repo
            .store_pendingspent(proof)
            .await
            .expect("store_pendingspent works");

        let (_loaded, state) = repo.load_proof(y).await.expect("load_proof works");
        assert_eq!(state, cdk07::State::PendingSpent);

        let pending = repo.list_pending().await.expect("list_pending works");
        assert!(pending.contains_key(&y));
    }

    #[tokio::test]
    async fn test_list_and_delete() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);

        let y1 = repo.store_new(test_proof()).await.unwrap();
        let _y2 = repo.store_new(test_proof()).await.unwrap();

        let all = repo.list_all().await.expect("list_all works");
        assert_eq!(all.len(), 2);

        let unspent = repo.list_unspent().await.expect("list_unspent works");
        assert_eq!(unspent.len(), 2);

        let deleted = repo.delete_proof(y1).await.expect("delete_proof works");
        assert!(deleted.is_some());

        let deleted2 = repo.delete_proof(y1).await.expect("delete_proof works");
        assert!(deleted2.is_none());

        let err = repo.load_proof(y1).await.unwrap_err();
        match err {
            Error::ProofNotFound(k) => assert_eq!(k, y1),
            other => panic!("expected ProofNotFound, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_mark_as_pendingspent() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);

        let y = repo.store_new(test_proof()).await.unwrap();
        let _proof = repo
            .mark_as_pendingspent(vec![y])
            .await
            .expect("mark_as_pendingspent works");

        let (_loaded, state) = repo.load_proof(y).await.unwrap();
        assert_eq!(state, cdk07::State::PendingSpent);

        let pending = repo.list_pending().await.unwrap();
        assert!(pending.contains_key(&y));

        let unspent = repo.list_unspent().await.unwrap();
        assert!(!unspent.contains_key(&y));
    }

    #[tokio::test]
    async fn test_mark_as_spent() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);

        let y = repo.store_new(test_proof()).await.unwrap();
        let _proof = repo
            .mark_as_pendingspent(vec![y])
            .await
            .expect("mark_as_pendingspent works");
        let _proof = repo
            .mark_pending_as_spent(y)
            .await
            .expect("mark_pending_as_spent works");

        let (_loaded, state) = repo.load_proof(y).await.unwrap();
        assert_eq!(state, cdk07::State::Spent);

        let pending = repo.list_pending().await.unwrap();
        assert!(!pending.contains_key(&y));

        let spent = repo.list_spent().await.unwrap();
        assert!(spent.contains_key(&y));
    }

    #[tokio::test]
    async fn test_mark_as_pendingspent_invalid_state_errors() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);

        let y = repo.store_pendingspent(test_proof()).await.unwrap();

        let err = repo.mark_as_pendingspent(vec![y]).await.unwrap_err();
        match err {
            Error::InvalidProofState(k) => assert_eq!(k, y),
            other => panic!("expected InvalidProofState, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_counter_initializes_and_increments() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = mintkeyset.id;

        assert_eq!(
            repo.reserve_counter(kid, 3).await.expect("reserve works"),
            0
        );
        assert_eq!(
            repo.reserve_counter(kid, 2).await.expect("reserve works"),
            3
        );
        assert_eq!(
            repo.reserve_counter(kid, 0).await.expect("reserve works"),
            5
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_reserve_counter_disjoint_ranges() {
        let repo = Arc::new(get_db(&wallet_id(), CurrencyUnit::Sat));
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = mintkeyset.id;

        const TASKS: u32 = 20;
        const PER_TASK: u32 = 7;

        let handles: Vec<_> = (0..TASKS)
            .map(|_| {
                let repo = repo.clone();
                tokio::spawn(async move { repo.reserve_counter(kid, PER_TASK).await })
            })
            .collect();
        let mut starts = Vec::new();
        for handle in handles {
            starts.push(handle.await.expect("task works").expect("reserve works"));
        }
        starts.sort_unstable();

        let expected: Vec<u32> = (0..TASKS).map(|i| i * PER_TASK).collect();
        assert_eq!(starts, expected);
        assert_eq!(
            repo.reserve_counter(kid, 0).await.expect("reserve works"),
            TASKS * PER_TASK
        );
    }

    #[tokio::test]
    async fn test_advance_counter_to_never_lowers() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = mintkeyset.id;

        repo.reserve_counter(kid, 50).await.expect("reserve works");
        repo.advance_counter_to(kid, 10)
            .await
            .expect("advance works");
        assert_eq!(
            repo.reserve_counter(kid, 0).await.expect("reserve works"),
            50
        );

        repo.advance_counter_to(kid, 100)
            .await
            .expect("advance works");
        assert_eq!(
            repo.reserve_counter(kid, 0).await.expect("reserve works"),
            100
        );
    }

    #[tokio::test]
    async fn release_counter_collapses_interleaved_reservations() {
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for order in orders {
            let repo = get_db(&wallet_id(), CurrencyUnit::Sat);
            let kid = core_tests::generate_random_ecash_keyset().0.id;
            let sizes = [3, 2, 4];
            let mut ranges = Vec::new();
            for n in sizes {
                ranges.push((repo.reserve_counter(kid, n).await.unwrap(), n));
            }
            for i in order {
                repo.release_counter(kid, ranges[i].0, ranges[i].1)
                    .await
                    .unwrap();
                repo.release_counter(kid, ranges[i].0, ranges[i].1)
                    .await
                    .unwrap();
            }
            assert_eq!(repo.reserve_counter(kid, 0).await.unwrap(), 0, "{order:?}");
        }

        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);
        let kid = core_tests::generate_random_ecash_keyset().0.id;
        let a = repo.reserve_counter(kid, 3).await.unwrap();
        let b = repo.reserve_counter(kid, 2).await.unwrap();
        repo.reserve_counter(kid, 4).await.unwrap();
        repo.release_counter(kid, b, 2).await.unwrap();
        repo.release_counter(kid, b, 2).await.unwrap();
        assert_eq!(repo.reserve_counter(kid, 0).await.unwrap(), 9);
        repo.release_counter(kid, a, 3).await.unwrap();
        assert_eq!(repo.reserve_counter(kid, 0).await.unwrap(), 9);
    }

    #[tokio::test]
    async fn test_store_new_keeps_existing_state() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);
        let proof = test_proof();

        let y = repo.store_new(proof.clone()).await.unwrap();
        repo.mark_as_pendingspent(vec![y]).await.unwrap();
        repo.store_new(proof).await.unwrap();

        let (_, state) = repo.load_proof(y).await.unwrap();
        assert_eq!(state, cdk07::State::PendingSpent);
    }

    #[tokio::test]
    async fn test_mark_as_pendingspent_is_all_or_nothing() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);

        let unspent = repo.store_new(test_proof()).await.unwrap();
        let pending = repo.store_pendingspent(test_proof()).await.unwrap();

        let err = repo
            .mark_as_pendingspent(vec![unspent, pending])
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidProofState(k) if k == pending));

        let (_, state) = repo.load_proof(unspent).await.unwrap();
        assert_eq!(state, cdk07::State::Unspent);
    }

    #[tokio::test]
    async fn test_store_load_delete_commitment() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);

        let key = cashu::SecretKey::generate();
        let sig = key.sign(&[0u8; 32]).unwrap();
        let ephemeral_keypair =
            secp256k1::Keypair::new_global(&mut bitcoin::secp256k1::rand::thread_rng());
        let ephemeral_secret = secp256k1::SecretKey::from_keypair(&ephemeral_keypair);
        let wallet_key =
            cashu::PublicKey::from(secp256k1::PublicKey::from_keypair(&ephemeral_keypair));

        repo.store_commitment(crate::SwapCommitmentRecord {
            inputs: vec![],
            outputs: vec![],
            expiry: 1000u64,
            commitment: sig,
            ephemeral_secret,
            body_content: "test_content".to_string(),
            wallet_key,
            premints: HashMap::new(),
            input_proofs: vec![],
            transaction: None,
        })
        .await
        .expect("store_commitment works");

        let record = repo
            .load_commitment(sig)
            .await
            .expect("load_commitment works");
        assert_eq!(record.expiry, 1000u64);
        assert_eq!(record.body_content, "test_content");
        assert!(record.premints.is_empty());

        repo.delete_commitment(sig)
            .await
            .expect("delete_commitment works");
        assert!(repo.load_commitment(sig).await.is_err());
    }

    #[test]
    fn commitment_stored_before_it_carried_a_transaction_still_loads() {
        let keys = secp256k1::Keypair::new_global(&mut bitcoin::secp256k1::rand::thread_rng());
        let record = crate::SwapCommitmentRecord {
            inputs: vec![],
            outputs: vec![],
            expiry: 1000u64,
            commitment: cashu::SecretKey::generate().sign(&[0u8; 32]).unwrap(),
            ephemeral_secret: secp256k1::SecretKey::from_keypair(&keys),
            body_content: "test_content".to_string(),
            wallet_key: cashu::PublicKey::from(secp256k1::PublicKey::from_keypair(&keys)),
            premints: HashMap::new(),
            input_proofs: vec![],
            transaction: None,
        };
        let payload = StoredCommitmentPayloadV2 {
            base: record.into(),
            input_proofs: vec![],
        };
        let ciphertext =
            crypto::encrypt_ecies(&borsh::to_vec(&payload).unwrap(), &keys.public_key()).unwrap();
        let stored = StoredCommitment::V2(EncryptedCommitmentPayloadV1 { ciphertext });

        let loaded = from_stored_commitment(stored, keys).unwrap();
        assert_eq!(loaded.expiry, 1000u64);
        assert!(loaded.transaction.is_none());
    }

    fn test_clowder_id() -> secp256k1::PublicKey {
        let keypair = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());

        secp256k1::PublicKey::from_keypair(&keypair)
    }

    #[tokio::test]
    async fn test_store_foreign_mint_proof() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);

        let clowder_id = test_clowder_id();
        let proof = test_proof();
        let expected_y = proof.y().expect("proof has valid y");

        let stored_y = repo
            .store_foreign_mint_proof(ForeignMintProof {
                clowder_id,
                proof: proof.clone(),
                reason: ForeignMintProofReason::MintOffline,
            })
            .await
            .expect("store_foreign_mint_proof works");
        assert_eq!(stored_y, expected_y);

        let loaded = repo
            .load_foreign_mint_proofs()
            .await
            .expect("load_foreign_mint_proofs works");
        assert_eq!(loaded.len(), 1);

        let stored = &loaded[0];
        assert_eq!(stored.clowder_id, clowder_id);
        assert_eq!(stored.proof, proof);
        assert!(matches!(stored.reason, ForeignMintProofReason::MintOffline));
    }

    #[tokio::test]
    async fn test_load_foreign_mint_proofs() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);

        let clowder_id_a = test_clowder_id();
        let clowder_id_b = test_clowder_id();

        let proof_a1 = test_proof();
        let proof_a2 = test_proof();
        let proof_b1 = test_proof();

        repo.store_foreign_mint_proof(ForeignMintProof {
            clowder_id: clowder_id_a,
            proof: proof_a1.clone(),
            reason: ForeignMintProofReason::MintOffline,
        })
        .await
        .expect("store first foreign mint proof");

        repo.store_foreign_mint_proof(ForeignMintProof {
            clowder_id: clowder_id_a,
            proof: proof_a2.clone(),
            reason: ForeignMintProofReason::WalletOffline,
        })
        .await
        .expect("store second foreign mint proof");

        repo.store_foreign_mint_proof(ForeignMintProof {
            clowder_id: clowder_id_b,
            proof: proof_b1.clone(),
            reason: ForeignMintProofReason::MintOffline,
        })
        .await
        .expect("store third foreign mint proof");

        let loaded = repo
            .load_foreign_mint_proofs()
            .await
            .expect("load_foreign_mint_proofs works");

        assert_eq!(loaded.len(), 3);
        assert!(loaded.iter().any(|entry| {
            entry.clowder_id == clowder_id_a
                && entry.proof == proof_a1
                && matches!(entry.reason, ForeignMintProofReason::MintOffline)
        }));
        assert!(loaded.iter().any(|entry| {
            entry.clowder_id == clowder_id_a
                && entry.proof == proof_a2
                && matches!(entry.reason, ForeignMintProofReason::WalletOffline)
        }));
        assert!(loaded.iter().any(|entry| {
            entry.clowder_id == clowder_id_b
                && entry.proof == proof_b1
                && matches!(entry.reason, ForeignMintProofReason::MintOffline)
        }));
    }

    #[tokio::test]
    async fn test_delete_foreign_mint_proof() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);

        let clowder_id_a = test_clowder_id();
        let clowder_id_b = test_clowder_id();

        let proof = test_proof();
        let y = proof.y().unwrap();
        let proof_2 = test_proof();
        let y_2 = proof_2.y().unwrap();

        repo.store_foreign_mint_proof(ForeignMintProof {
            clowder_id: clowder_id_a,
            proof: proof.clone(),
            reason: ForeignMintProofReason::MintOffline,
        })
        .await
        .expect("store proof for first clowder");

        repo.store_foreign_mint_proof(ForeignMintProof {
            clowder_id: clowder_id_a,
            proof: proof_2.clone(),
            reason: ForeignMintProofReason::MintOffline,
        })
        .await
        .expect("store proof_2 for first clowder");

        repo.store_foreign_mint_proof(ForeignMintProof {
            clowder_id: clowder_id_b,
            proof: proof.clone(),
            reason: ForeignMintProofReason::WalletOffline,
        })
        .await
        .expect("store proof for second clowder");

        let loaded = repo
            .load_foreign_mint_proofs()
            .await
            .expect("load before delete");
        assert_eq!(loaded.len(), 3);

        repo.delete_foreign_mint_proofs(clowder_id_a, vec![y, y_2])
            .await
            .expect("delete_foreign_mint_proofs works");

        let loaded = repo
            .load_foreign_mint_proofs()
            .await
            .expect("load after delete");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].clowder_id, clowder_id_b);
        assert_eq!(loaded[0].proof, proof);
        assert!(matches!(
            loaded[0].reason,
            ForeignMintProofReason::WalletOffline
        ));

        repo.delete_foreign_mint_proofs(clowder_id_b, vec![y])
            .await
            .expect("delete remaining foreign mint proof");

        let loaded = repo
            .load_foreign_mint_proofs()
            .await
            .expect("load after deleting all records");
        assert!(loaded.is_empty());
    }

    #[tokio::test]
    async fn migration_journal_moves_proofs_out_of_the_pocket() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let amounts = [1u64, 2, 4, 8].map(Amount::from);
        let [unspent, held, spent, beta] =
            core_tests::generate_random_ecash_proofs(&keyset, &amounts)
                .try_into()
                .expect("four proofs");
        let y1 = repo.store_new(unspent.clone()).await.expect("store");
        let y2 = repo.store_pendingspent(held.clone()).await.expect("store");
        let y3 = repo.store_new(spent).await.expect("store");
        repo.mark_as_pendingspent(vec![y3]).await.expect("reserve");
        repo.mark_pending_as_spent(y3).await.expect("spend");
        let header = MigrationJournalHeader {
            substitute_url: url::Url::parse("https://sub.example/").expect("valid url"),
            substitute_clowder_id: crate::test_utils::tests::test_pub_key(),
            alpha_id: crate::test_utils::tests::test_other_pub_key(),
            evidence_digest: [0x11; 32],
        };
        let key = cashu::SecretKey::generate();

        let err = repo
            .put(header.clone(), vec![(y1, key.clone()), (y3, key.clone())])
            .await
            .expect_err("spent proof refused");
        assert!(matches!(err, Error::InvalidProofState(y) if y == y3));
        assert!(repo.load().await.expect("load").is_empty());

        repo.put(header.clone(), vec![(y1, key.clone()), (y2, key.clone())])
            .await
            .expect("put works");
        assert_eq!(repo.list_all().await.expect("list"), vec![y3]);

        repo.update(
            vec![y1],
            MigrationJournalState::Exchanged(vec![beta.clone()]),
        )
        .await
        .expect("update works");
        let entries = repo.load().await.expect("load");
        assert_eq!(entries[&y1].header, header);
        assert_eq!(entries[&y1].proof, unspent);
        assert_eq!(entries[&y1].exchange_key, key);
        assert_eq!(
            entries[&y1].state,
            MigrationJournalState::Exchanged(vec![beta])
        );
        assert_eq!(entries[&y2].proof, held);
        assert_eq!(entries[&y2].state, MigrationJournalState::Held);

        repo.update(vec![y1], MigrationJournalState::Swapped)
            .await
            .expect("update works");
        repo.prune_swapped().await.expect("prune");
        let entries = repo.load().await.expect("load");
        assert_eq!(entries.keys().collect::<Vec<_>>(), vec![&y2]);

        repo.update(vec![y2], MigrationJournalState::Swapped)
            .await
            .expect("update works");
        repo.prune_swapped().await.expect("prune");
        assert!(repo.load().await.expect("load").is_empty());
    }

    #[tokio::test]
    async fn migration_journal_keeps_entries_of_each_outage() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let [held, unspent] =
            core_tests::generate_random_ecash_proofs(&keyset, &[1u64, 2].map(Amount::from))
                .try_into()
                .expect("two proofs");
        let y1 = repo.store_pendingspent(held).await.expect("store");
        let y2 = repo.store_new(unspent).await.expect("store");
        let first = MigrationJournalHeader {
            substitute_url: url::Url::parse("https://sub.example/").expect("valid url"),
            substitute_clowder_id: crate::test_utils::tests::test_pub_key(),
            alpha_id: crate::test_utils::tests::test_other_pub_key(),
            evidence_digest: [0x11; 32],
        };
        let second = MigrationJournalHeader {
            alpha_id: first.substitute_clowder_id,
            evidence_digest: [0x22; 32],
            ..first.clone()
        };

        repo.put(first.clone(), vec![(y1, cashu::SecretKey::generate())])
            .await
            .expect("first outage");
        repo.put(second.clone(), vec![(y2, cashu::SecretKey::generate())])
            .await
            .expect("second outage while the first holds a payment");

        let entries = repo.load().await.expect("load");
        assert_eq!(entries[&y1].header, first);
        assert_eq!(entries[&y2].header, second);
    }

    #[tokio::test]
    async fn migration_journal_rehead_moves_only_that_headers_entries() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let [held, unspent, other] =
            core_tests::generate_random_ecash_proofs(&keyset, &[1u64, 2, 4].map(Amount::from))
                .try_into()
                .expect("three proofs");
        let y1 = repo.store_pendingspent(held).await.expect("store");
        let y2 = repo.store_new(unspent).await.expect("store");
        let y3 = repo.store_new(other).await.expect("store");
        let old = MigrationJournalHeader {
            substitute_url: url::Url::parse("https://sub.example/").expect("valid url"),
            substitute_clowder_id: crate::test_utils::tests::test_pub_key(),
            alpha_id: crate::test_utils::tests::test_other_pub_key(),
            evidence_digest: [0x11; 32],
        };
        let other_outage = MigrationJournalHeader {
            evidence_digest: [0x22; 32],
            ..old.clone()
        };
        let new = MigrationJournalHeader {
            substitute_url: url::Url::parse("https://moved.example/").expect("valid url"),
            substitute_clowder_id: crate::test_utils::tests::test_other_pub_key(),
            evidence_digest: [0x33; 32],
            ..old.clone()
        };
        repo.put(
            old.clone(),
            vec![
                (y1, cashu::SecretKey::generate()),
                (y2, cashu::SecretKey::generate()),
            ],
        )
        .await
        .expect("put works");
        repo.put(
            other_outage.clone(),
            vec![(y3, cashu::SecretKey::generate())],
        )
        .await
        .expect("put works");
        let before = repo.load().await.expect("load");

        repo.rehead(old, new.clone()).await.expect("rehead works");

        let after = repo.load().await.expect("load");
        for y in [y1, y2] {
            assert_eq!(after[&y].header, new);
            assert_eq!(after[&y].proof, before[&y].proof);
            assert_eq!(after[&y].exchange_key, before[&y].exchange_key);
            assert_eq!(after[&y].state, before[&y].state);
        }
        assert_eq!(after[&y1].state, MigrationJournalState::Held);
        assert_eq!(after[&y3], before[&y3]);
    }

    #[tokio::test]
    async fn proof_listings_follow_every_writer() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);
        let keys = |m: HashMap<cdk01::PublicKey, cdk00::Proof>| {
            let mut ys: Vec<_> = m.into_keys().collect();
            ys.sort();
            ys
        };
        let p2 = test_proof();
        let y1 = repo.store_new(test_proof()).await.unwrap();
        let y2 = repo.store_new(p2.clone()).await.unwrap();
        let y3 = repo.store_pendingspent(test_proof()).await.unwrap();
        let y4 = repo.store_new(test_proof()).await.unwrap();
        repo.mark_as_pendingspent(vec![y1]).await.unwrap();
        repo.store_pendingspent(p2.clone()).await.unwrap();
        repo.mark_pending_as_spent(y3).await.unwrap();
        repo.delete_proof(y1).await.unwrap();
        repo.store_new(p2).await.unwrap();
        let header = MigrationJournalHeader {
            substitute_url: url::Url::parse("https://sub.example/").expect("valid url"),
            substitute_clowder_id: crate::test_utils::tests::test_pub_key(),
            alpha_id: crate::test_utils::tests::test_other_pub_key(),
            evidence_digest: [0x11; 32],
        };
        repo.put(header, vec![(y4, cashu::SecretKey::generate())])
            .await
            .unwrap();

        assert!(repo.list_unspent().await.unwrap().is_empty());
        assert_eq!(keys(repo.list_pending().await.unwrap()), vec![y2]);
        assert_eq!(keys(repo.list_spent().await.unwrap()), vec![y3]);

        repo.revert_pendingspent_to_unspent(y2).await.unwrap();
        assert_eq!(keys(repo.list_unspent().await.unwrap()), vec![y2]);
        assert!(repo.list_pending().await.unwrap().is_empty());

        repo.delete_repo().await.unwrap();
        let y5 = repo.store_new(test_proof()).await.unwrap();
        assert_eq!(keys(repo.list_unspent().await.unwrap()), vec![y5]);
        assert!(repo.list_spent().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn proof_listing_reads_only_matching_records() {
        let repo = get_db(&wallet_id(), CurrencyUnit::Sat);
        let unspent = repo.store_new(test_proof()).await.unwrap();
        let pending = repo.store_pendingspent(test_proof()).await.unwrap();

        let write_txn = repo.db.begin_write().unwrap();
        write_txn
            .open_table(repo.proof_table)
            .unwrap()
            .insert(unspent.to_bytes().as_slice(), vec![0xff; 8])
            .unwrap();
        write_txn.commit().unwrap();

        let listed = repo.list_pending().await.unwrap();
        assert_eq!(listed.into_keys().collect::<Vec<_>>(), vec![pending]);
        assert!(repo.list_unspent().await.is_err());
    }

    fn reopenable_db() -> (Arc<Database>, bitcoin::secp256k1::Keypair) {
        let db = Arc::new(
            redb::Builder::new()
                .create_with_backend(redb::backends::InMemoryBackend::new())
                .expect("can create in-memory redb"),
        );
        let keys = secp256k1::Keypair::new_global(&mut bitcoin::secp256k1::rand::thread_rng());
        (db, keys)
    }

    fn open(db: &Arc<Database>, keys: bitcoin::secp256k1::Keypair) -> PocketDB {
        let repo = PocketDB::new(db.clone(), &wallet_id(), &CurrencyUnit::Sat, keys).unwrap();
        repo.release_leftover_reservations().unwrap();
        repo
    }

    #[tokio::test]
    async fn crash_before_commitment_releases_reservation() {
        let (db, keys) = reopenable_db();
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = mintkeyset.id;
        let repo = open(&db, keys);
        assert_eq!(repo.reserve_counter(kid, 3).await.unwrap(), 0);
        assert_eq!(repo.reserve_counter(kid, 2).await.unwrap(), 3);
        repo.release_counter(kid, 0, 3).await.unwrap();
        drop(repo);

        let repo = open(&db, keys);
        assert_eq!(repo.reserve_counter(kid, 0).await.unwrap(), 0);
        assert_eq!(repo.reserve_counter(kid, 1).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn cleared_reservations_survive_reopen() {
        let (db, keys) = reopenable_db();
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = mintkeyset.id;
        let repo = open(&db, keys);
        let start = repo.reserve_counter(kid, 2).await.unwrap();
        repo.clear_reservations(vec![(kid, start, 2)])
            .await
            .unwrap();
        drop(repo);

        let repo = open(&db, keys);
        assert_eq!(repo.reserve_counter(kid, 0).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn reopen_keeps_counters_of_a_reservation_whose_commitment_was_sent() {
        let (db, keys) = reopenable_db();
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = mintkeyset.id;
        let repo = open(&db, keys);
        assert_eq!(repo.reserve_counter(kid, 2).await.unwrap(), 0);
        assert_eq!(repo.reserve_counter(kid, 1).await.unwrap(), 2);
        repo.mark_reservations_sent(vec![(kid, 2, 1)])
            .await
            .unwrap();
        drop(repo);

        let repo = open(&db, keys);
        assert_eq!(repo.reserve_counter(kid, 0).await.unwrap(), 3);
        drop(repo);
        let repo = open(&db, keys);
        assert_eq!(repo.reserve_counter(kid, 0).await.unwrap(), 3);
    }

    #[tokio::test]
    async fn sent_reservation_is_still_released_on_a_definite_rejection() {
        let (db, keys) = reopenable_db();
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = mintkeyset.id;
        let repo = open(&db, keys);
        assert_eq!(repo.reserve_counter(kid, 2).await.unwrap(), 0);
        repo.mark_reservations_sent(vec![(kid, 0, 2)])
            .await
            .unwrap();
        repo.release_counter(kid, 0, 2).await.unwrap();
        assert_eq!(repo.reserve_counter(kid, 0).await.unwrap(), 0);
    }
}
