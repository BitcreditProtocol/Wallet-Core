use crate::{
    NostrEventOffset, NostrQueuedMessage, NostrRepository, PushClaim, PushClaimState,
    error::{Error, Result},
};
use async_trait::async_trait;
use bcr_wallet_core::crypto;
use borsh::{BorshDeserialize, BorshSerialize};
use nostr::types::Timestamp;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition, TableError};
use std::sync::Arc;
use tokio::task::spawn_blocking;
use uuid::Uuid;

///////////////////////////////////////////// NostrEventOffsetEntry
#[derive(Debug, Clone)]
pub struct NostrEventOffsetEntry {
    pub event_id: String,
    pub time: Timestamp,
    pub success: bool,
}

impl From<NostrEventOffsetEntry> for NostrEventOffset {
    fn from(value: NostrEventOffsetEntry) -> Self {
        Self {
            event_id: value.event_id,
            time: value.time,
            success: value.success,
        }
    }
}

impl From<NostrEventOffset> for NostrEventOffsetEntry {
    fn from(value: NostrEventOffset) -> Self {
        Self {
            event_id: value.event_id,
            time: value.time,
            success: value.success,
        }
    }
}

///////////////////////////////////////////// NostrQueuedMessageEntry
#[derive(Debug, Clone)]
pub struct NostrQueuedMessageEntry {
    pub id: String,
    pub recipient: Option<String>,
    pub payload: String,
    pub created: time::OffsetDateTime,
    pub last_try: time::OffsetDateTime,
    pub num_retries: i32,
    pub max_retries: i32,
    pub processing_started_at: time::OffsetDateTime,
}

impl From<NostrQueuedMessageEntry> for NostrQueuedMessage {
    fn from(value: NostrQueuedMessageEntry) -> Self {
        Self {
            id: value.id,
            recipient: value.recipient,
            payload: value.payload,
        }
    }
}

impl NostrQueuedMessageEntry {
    fn from(value: NostrQueuedMessage, max_retries: i32) -> Self {
        Self {
            id: value.id,
            recipient: value.recipient,
            payload: value.payload,
            created: time::OffsetDateTime::now_utc(),
            last_try: time::OffsetDateTime::from_unix_timestamp(0).expect("valid"),
            num_retries: 0,
            max_retries,
            processing_started_at: time::OffsetDateTime::from_unix_timestamp(0).expect("valid"),
        }
    }
}
///////////////////////////////////////////// Stored envelopes
/// StoredNostrEventOffset is a versioned, borsh-serialized processed event
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum StoredNostrEventOffset {
    V1(StoredNostrEventOffsetPayloadV1),
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredNostrEventOffsetPayloadV1 {
    event_id: String,
    time: u64,
    success: bool,
}

pub(super) fn encode_event_offset(entry: &NostrEventOffsetEntry) -> Result<Vec<u8>> {
    borsh::to_vec(&StoredNostrEventOffset::V1(
        StoredNostrEventOffsetPayloadV1 {
            event_id: entry.event_id.clone(),
            time: entry.time.as_secs(),
            success: entry.success,
        },
    ))
    .map_err(|e| Error::BorshSerialization(e.to_string()))
}

pub(super) fn decode_event_offset(bytes: &[u8]) -> Result<NostrEventOffsetEntry> {
    let StoredNostrEventOffset::V1(payload) =
        borsh::from_slice(bytes).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    Ok(NostrEventOffsetEntry {
        event_id: payload.event_id,
        time: Timestamp::from(payload.time),
        success: payload.success,
    })
}

/// StoredPushClaim is a versioned, borsh-serialized push receipt and reclaim state
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum StoredPushClaim {
    V1(StoredPushClaimPayloadV1),
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct StoredPushClaimPayloadV1 {
    event_id: String,
    received_at: Option<u64>,
    claimed_at: Option<u64>,
    completed_at: Option<u64>,
    owner: Option<u128>,
    attempts: u32,
    retry_at: Option<u64>,
}

pub(super) fn encode_push_claim(claim: &PushClaim) -> Result<Vec<u8>> {
    borsh::to_vec(&StoredPushClaim::V1(StoredPushClaimPayloadV1 {
        event_id: claim.event_id.clone(),
        received_at: claim.received_at.map(|t| t.as_secs()),
        claimed_at: claim.claimed_at.map(|t| t.as_secs()),
        completed_at: claim.completed_at.map(|t| t.as_secs()),
        owner: claim.owner.map(|o| o.as_u128()),
        attempts: claim.attempts,
        retry_at: claim.retry_at.map(|t| t.as_secs()),
    }))
    .map_err(|e| Error::BorshSerialization(e.to_string()))
}

fn decode_push_claim(bytes: &[u8]) -> Result<PushClaim> {
    let StoredPushClaim::V1(p) =
        borsh::from_slice(bytes).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    Ok(PushClaim {
        event_id: p.event_id,
        received_at: p.received_at.map(Timestamp::from),
        claimed_at: p.claimed_at.map(Timestamp::from),
        completed_at: p.completed_at.map(Timestamp::from),
        owner: p.owner.map(Uuid::from_u128),
        attempts: p.attempts,
        retry_at: p.retry_at.map(Timestamp::from),
    })
}

/// StoredNostrQueuedMessage is a versioned, encrypted, borsh-serialized queued message
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) enum StoredNostrQueuedMessage {
    V1(EncryptedNostrQueuedMessagePayloadV1),
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(super) struct EncryptedNostrQueuedMessagePayloadV1 {
    ciphertext: Vec<u8>,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
struct StoredNostrQueuedMessagePayloadV1 {
    id: String,
    recipient: Option<String>,
    payload: String,
    created_nanos: i128,
    last_try_nanos: i128,
    num_retries: i32,
    max_retries: i32,
    processing_started_at_nanos: i128,
}

pub(super) fn encode_queued_message(
    entry: &NostrQueuedMessageEntry,
    keys: &bitcoin::secp256k1::Keypair,
) -> Result<Vec<u8>> {
    let payload = StoredNostrQueuedMessagePayloadV1 {
        id: entry.id.clone(),
        recipient: entry.recipient.clone(),
        payload: entry.payload.clone(),
        created_nanos: entry.created.unix_timestamp_nanos(),
        last_try_nanos: entry.last_try.unix_timestamp_nanos(),
        num_retries: entry.num_retries,
        max_retries: entry.max_retries,
        processing_started_at_nanos: entry.processing_started_at.unix_timestamp_nanos(),
    };
    let encoded = borsh::to_vec(&payload).map_err(|e| Error::BorshSerialization(e.to_string()))?;
    let ciphertext = crypto::encrypt_ecies(&encoded, &keys.public_key())?;
    borsh::to_vec(&StoredNostrQueuedMessage::V1(
        EncryptedNostrQueuedMessagePayloadV1 { ciphertext },
    ))
    .map_err(|e| Error::BorshSerialization(e.to_string()))
}

fn decode_queued_message(
    bytes: &[u8],
    keys: &bitcoin::secp256k1::Keypair,
) -> Result<NostrQueuedMessageEntry> {
    let decode_err = |e: std::io::Error| Error::BorshSerialization(e.to_string());
    let time_err = |e| Error::Custom(format!("invalid queued message timestamp: {e}"));
    let StoredNostrQueuedMessage::V1(encrypted) = borsh::from_slice(bytes).map_err(decode_err)?;
    let decrypted = crypto::decrypt_ecies(&encrypted.ciphertext, &keys.secret_key())?;
    let p: StoredNostrQueuedMessagePayloadV1 = borsh::from_slice(&decrypted).map_err(decode_err)?;
    Ok(NostrQueuedMessageEntry {
        id: p.id,
        recipient: p.recipient,
        payload: p.payload,
        created: time::OffsetDateTime::from_unix_timestamp_nanos(p.created_nanos)
            .map_err(time_err)?,
        last_try: time::OffsetDateTime::from_unix_timestamp_nanos(p.last_try_nanos)
            .map_err(time_err)?,
        num_retries: p.num_retries,
        max_retries: p.max_retries,
        processing_started_at: time::OffsetDateTime::from_unix_timestamp_nanos(
            p.processing_started_at_nanos,
        )
        .map_err(time_err)?,
    })
}

///////////////////////////////////////////// NostrDB
const PUSH_CLAIM_LEASE_SECS: u64 = 120;
const PUSH_RETRY_BASE_SECS: u64 = 60;
const PUSH_RETRY_MAX_SECS: u64 = 24 * 60 * 60;
const PUSH_MAX_ATTEMPTS: u32 = 16;
const PUSH_RETRY_BATCH: usize = 64;

#[derive(Clone, Copy)]
struct PushTables {
    claims: TableDefinition<'static, &'static [u8], Vec<u8>>,
    retries: TableDefinition<'static, &'static [u8], u64>,
}

fn push_claim_state(claim: &PushClaim, now: u64) -> Option<PushClaimState> {
    if claim.completed_at.is_some() {
        return Some(PushClaimState::Done);
    }
    let leased = claim
        .claimed_at
        .is_some_and(|t| now.saturating_sub(t.as_secs()) < PUSH_CLAIM_LEASE_SECS);
    let backing_off = claim.retry_at.is_some_and(|t| now < t.as_secs());
    (leased || backing_off).then_some(PushClaimState::Held)
}

fn push_retry_delay(attempts: u32) -> u64 {
    PUSH_RETRY_BASE_SECS
        .checked_shl(attempts.saturating_sub(1))
        .map_or(PUSH_RETRY_MAX_SECS, |d| d.min(PUSH_RETRY_MAX_SECS))
}

pub struct NostrDB {
    db: Arc<Database>,
    keys: bitcoin::secp256k1::Keypair,
    last_offset_table: TableDefinition<'static, &'static [u8], u64>,
    offset_entry_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    queued_message_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    dead_letter_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
    push_tables: PushTables,
}

impl NostrDB {
    const OFFSET_ENTRY_DB_NAME: &'static str = "offset_entry";
    const LAST_OFFSET_DB_NAME: &'static str = "last_offset";
    const QUEUED_MESSAGE_DB_NAME: &'static str = "queued_message";
    const DEAD_LETTER_DB_NAME: &'static str = "dead_letter";
    const PUSH_CLAIM_DB_NAME: &'static str = "push_claim";
    const PUSH_RETRY_DB_NAME: &'static str = "push_retry";
    const CURRENT_OFFSET_UNIQUE_ID: &'static str = "current_offset";
    const NOSTR_QUEUE_PROCESSING_TIMEOUT_SECS: i64 = 60;

    pub(super) fn offset_entry_table_name(wallet_id: &str) -> String {
        format!("{wallet_id}_{}", Self::OFFSET_ENTRY_DB_NAME)
    }

    pub(super) fn queued_message_table_name(wallet_id: &str) -> String {
        format!("{wallet_id}_{}", Self::QUEUED_MESSAGE_DB_NAME)
    }

    pub(super) fn dead_letter_table_name(wallet_id: &str) -> String {
        format!("{wallet_id}_{}", Self::DEAD_LETTER_DB_NAME)
    }

    pub(super) fn push_claim_table_name(wallet_id: &str) -> String {
        format!("{wallet_id}_{}", Self::PUSH_CLAIM_DB_NAME)
    }

    pub fn new(
        db: Arc<Database>,
        wallet_id: &str,
        keys: bitcoin::secp256k1::Keypair,
    ) -> Result<Self> {
        // Leak once to get static string, because of dynamically generated table names
        let offset_entry_name: &'static str =
            Box::leak(format!("{wallet_id}_{}", Self::OFFSET_ENTRY_DB_NAME).into_boxed_str());
        // Leak once to get static string, because of dynamically generated table names
        let last_offset_name: &'static str =
            Box::leak(format!("{wallet_id}_{}", Self::LAST_OFFSET_DB_NAME).into_boxed_str());
        // Leak once to get static string, because of dynamically generated table names
        let queued_message_name: &'static str =
            Box::leak(format!("{wallet_id}_{}", Self::QUEUED_MESSAGE_DB_NAME).into_boxed_str());
        // Leak once to get static string, because of dynamically generated table names
        let dead_letter_name: &'static str =
            Box::leak(format!("{wallet_id}_{}", Self::DEAD_LETTER_DB_NAME).into_boxed_str());

        let push_claim_name: &'static str =
            Box::leak(Self::push_claim_table_name(wallet_id).into_boxed_str());
        let push_retry_name: &'static str =
            Box::leak(format!("{wallet_id}_{}", Self::PUSH_RETRY_DB_NAME).into_boxed_str());

        let offset_entry_table = TableDefinition::new(offset_entry_name);
        let last_offset_table = TableDefinition::new(last_offset_name);
        let queued_message_table = TableDefinition::new(queued_message_name);
        let dead_letter_table = TableDefinition::new(dead_letter_name);

        Ok(Self {
            db,
            keys,
            offset_entry_table,
            last_offset_table,
            queued_message_table,
            dead_letter_table,
            push_tables: PushTables {
                claims: TableDefinition::new(push_claim_name),
                retries: TableDefinition::new(push_retry_name),
            },
        })
    }

    /// Backdates the lease of a held push claim past its expiry, as the passing of time would
    #[cfg(feature = "test-utils")]
    pub async fn expire_push_claim(&self, event_id: &str) -> Result<()> {
        let db = self.db.clone();
        let tables = self.push_tables;
        let id = event_id.to_owned();
        spawn_blocking(move || {
            let expired = Timestamp::from(
                Timestamp::now()
                    .as_secs()
                    .saturating_sub(PUSH_CLAIM_LEASE_SECS),
            );
            Self::update_push_claim_sync(db, tables, &id, |c| {
                let held = c.completed_at.is_none() && c.claimed_at.is_some();
                if held {
                    c.claimed_at = Some(expired);
                }
                held
            })
        })
        .await??;
        Ok(())
    }

    ///////////////////////////////////////////// Push Claim
    fn update_push_claim(
        txn: &redb::WriteTransaction,
        tables: PushTables,
        event_id: &str,
        update: impl FnOnce(&mut PushClaim) -> bool,
    ) -> Result<PushClaim> {
        let mut claims = txn.open_table(tables.claims)?;
        let mut claim = match claims.get(event_id.as_bytes())? {
            Some(v) => decode_push_claim(v.value().as_slice())?,
            None => PushClaim {
                event_id: event_id.to_owned(),
                ..Default::default()
            },
        };
        if update(&mut claim) {
            claims.insert(event_id.as_bytes(), encode_push_claim(&claim)?)?;
            let mut retries = txn.open_table(tables.retries)?;
            match (claim.completed_at, claim.retry_at) {
                (None, Some(at)) => retries.insert(event_id.as_bytes(), at.as_secs())?,
                _ => retries.remove(event_id.as_bytes())?,
            };
        }
        Ok(claim)
    }

    fn update_push_claim_sync(
        db: Arc<Database>,
        tables: PushTables,
        event_id: &str,
        update: impl FnOnce(&mut PushClaim) -> bool,
    ) -> Result<PushClaim> {
        let write_txn = db.begin_write()?;
        let claim = Self::update_push_claim(&write_txn, tables, event_id, update)?;
        write_txn.commit()?;
        Ok(claim)
    }

    fn get_push_claim_sync(
        db: Arc<Database>,
        tables: PushTables,
        event_id: &str,
    ) -> Result<Option<PushClaim>> {
        let read_txn = db.begin_read()?;
        match read_txn.open_table(tables.claims) {
            Ok(table) => table
                .get(event_id.as_bytes())?
                .map(|v| decode_push_claim(v.value().as_slice()))
                .transpose(),
            Err(TableError::TableDoesNotExist(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn claim_push_event_sync(
        db: Arc<Database>,
        tables: PushTables,
        event_id: &str,
    ) -> Result<PushClaimState> {
        let now = Timestamp::now();
        let settled = Self::get_push_claim_sync(db.clone(), tables, event_id)?
            .and_then(|claim| push_claim_state(&claim, now.as_secs()));
        if let Some(state) = settled {
            return Ok(state);
        }
        let mut state = PushClaimState::Held;
        Self::update_push_claim_sync(db, tables, event_id, |c| {
            if let Some(settled) = push_claim_state(c, now.as_secs()) {
                state = settled;
                return false;
            }
            let owner = Uuid::new_v4();
            c.claimed_at = Some(now);
            c.owner = Some(owner);
            state = PushClaimState::Claimed(owner);
            true
        })?;
        Ok(state)
    }

    fn complete_push_claim_sync(
        db: Arc<Database>,
        tables: PushTables,
        offset_entry_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        last_offset_table: TableDefinition<'static, &'static [u8], u64>,
        event_id: &str,
        time: Option<Timestamp>,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;
        Self::update_push_claim(&write_txn, tables, event_id, |c| {
            c.completed_at.get_or_insert(Timestamp::now());
            c.owner = None;
            c.retry_at = None;
            true
        })?;
        if let Some(time) = time {
            let entry = NostrEventOffsetEntry {
                event_id: event_id.to_owned(),
                time,
                success: true,
            };
            Self::put_event_offset(&write_txn, offset_entry_table, last_offset_table, &entry)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    fn due_push_retries_sync(db: Arc<Database>, tables: PushTables) -> Result<Vec<String>> {
        let now = Timestamp::now().as_secs();
        let read_txn = db.begin_read()?;
        let table = match read_txn.open_table(tables.retries) {
            Ok(table) => table,
            Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut due = Vec::new();
        for row in table.iter()? {
            let (id, at) = row?;
            if at.value() <= now {
                due.push(String::from_utf8_lossy(id.value()).into_owned());
                if due.len() == PUSH_RETRY_BATCH {
                    break;
                }
            }
        }
        Ok(due)
    }

    ///////////////////////////////////////////// Event Offset
    fn current_offset_sync(
        db: Arc<Database>,
        last_offset_table: TableDefinition<'static, &'static [u8], u64>,
    ) -> Result<Timestamp> {
        let read_txn = db.begin_read()?;

        match read_txn.open_table(last_offset_table) {
            Ok(table) => {
                let entry = table.get(Self::CURRENT_OFFSET_UNIQUE_ID.as_bytes())?;
                match entry {
                    Some(t) => Ok(Timestamp::from(t.value())),
                    None => Ok(Timestamp::zero()),
                }
            }
            Err(TableError::TableDoesNotExist(_)) => Ok(Timestamp::zero()),
            Err(e) => Err(e.into()),
        }
    }

    fn is_processed_sync(
        db: Arc<Database>,
        offset_entry_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        event_id: String,
    ) -> Result<bool> {
        let read_txn = db.begin_read()?;

        match read_txn.open_table(offset_entry_table) {
            Ok(table) => {
                let entry = table.get(event_id.as_bytes())?;
                match entry {
                    Some(e) => {
                        decode_event_offset(e.value().as_slice())?;
                        Ok(true)
                    }
                    None => Ok(false),
                }
            }
            Err(TableError::TableDoesNotExist(_)) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn put_event_offset(
        txn: &redb::WriteTransaction,
        offset_entry_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        last_offset_table: TableDefinition<'static, &'static [u8], u64>,
        entry: &NostrEventOffsetEntry,
    ) -> Result<()> {
        {
            let mut table = txn.open_table(offset_entry_table)?;

            table.insert(entry.event_id.as_bytes(), encode_event_offset(entry)?)?;
        }

        {
            let mut table = txn.open_table(last_offset_table)?;
            let offset = table
                .get(Self::CURRENT_OFFSET_UNIQUE_ID.as_bytes())?
                .map(|v| v.value())
                .unwrap_or_default();
            let next = offset.max(entry.time.as_secs());
            table.insert(Self::CURRENT_OFFSET_UNIQUE_ID.as_bytes(), next)?;
        }
        Ok(())
    }

    fn add_event_sync(
        db: Arc<Database>,
        offset_entry_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        last_offset_table: TableDefinition<'static, &'static [u8], u64>,
        entry: NostrEventOffsetEntry,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;
        Self::put_event_offset(&write_txn, offset_entry_table, last_offset_table, &entry)?;
        write_txn.commit()?;
        Ok(())
    }

    ///////////////////////////////////////////// Event Offset
    fn add_retry_message_sync(
        db: Arc<Database>,
        queued_message_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
        entry: NostrQueuedMessageEntry,
    ) -> Result<()> {
        let id = entry.id.clone();
        let write_txn = db.begin_write()?;

        {
            let mut table = write_txn.open_table(queued_message_table)?;

            table.insert(id.as_bytes(), encode_queued_message(&entry, &keys)?)?;
        }

        write_txn.commit()?;
        Ok(())
    }

    fn get_retry_messages_sync(
        db: Arc<Database>,
        queued_message_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
        limit: u64,
    ) -> Result<Vec<NostrQueuedMessageEntry>> {
        let now = time::OffsetDateTime::now_utc();
        let retry_before = now - time::Duration::seconds(Self::NOSTR_QUEUE_PROCESSING_TIMEOUT_SECS);

        let write_txn = db.begin_write()?;

        let res = {
            let mut table = write_txn.open_table(queued_message_table)?;
            let mut res = Vec::new();
            for (_, v) in table.range::<&[u8]>(..)?.flatten() {
                let entry = match decode_queued_message(v.value().as_slice(), &keys) {
                    Ok(entry) => entry,
                    Err(e) => {
                        tracing::warn!("Skipping undecodable queued nostr message: {e}");
                        continue;
                    }
                };
                if entry.processing_started_at < retry_before {
                    res.push(entry);
                }
            }

            res.sort_by_key(|msg| (msg.last_try, msg.created));
            res.truncate(limit as usize);

            // set processing_started_at to avoid retrying before the backoff time
            for to_update in res.iter_mut() {
                to_update.processing_started_at = time::OffsetDateTime::now_utc();
                table.insert(
                    to_update.id.as_bytes(),
                    encode_queued_message(to_update, &keys)?,
                )?;
            }

            res
        };

        write_txn.commit()?;

        Ok(res)
    }

    fn fail_retry_sync(
        db: Arc<Database>,
        queued_message_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        dead_letter_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        keys: bitcoin::secp256k1::Keypair,
        id: String,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;

        {
            let mut table = write_txn.open_table(queued_message_table)?;
            let old_value = table.get(id.as_bytes())?.map(|v| v.value());

            if let Some(old_value) = old_value {
                let mut entry = decode_queued_message(old_value.as_slice(), &keys)?;

                entry.num_retries += 1;
                if entry.num_retries >= entry.max_retries {
                    // remove from retry entries
                    table.remove(id.as_bytes())?;

                    // add to dead letter table for book keeping
                    let mut table = write_txn.open_table(dead_letter_table)?;

                    table.insert(id.as_bytes(), encode_queued_message(&entry, &keys)?)?;
                } else {
                    entry.last_try = time::OffsetDateTime::now_utc();
                    entry.processing_started_at =
                        time::OffsetDateTime::from_unix_timestamp(0).expect("valid");

                    table.insert(id.as_bytes(), encode_queued_message(&entry, &keys)?)?;
                }
            }
        }

        write_txn.commit()?;
        Ok(())
    }

    fn succeed_retry_sync(
        db: Arc<Database>,
        queued_message_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        id: String,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;

        {
            let mut table = write_txn.open_table(queued_message_table)?;
            table.remove(id.as_bytes())?;
        }

        write_txn.commit()?;
        Ok(())
    }

    ///////////////////////////////////////////// Delete Repo
    fn delete_repo_sync(
        db: Arc<Database>,
        offset_entry_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        last_offset_table: TableDefinition<'static, &'static [u8], u64>,
        queued_message_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        dead_letter_table: TableDefinition<'static, &'static [u8], Vec<u8>>,
        push_tables: PushTables,
    ) -> Result<()> {
        let write_txn = db.begin_write()?;

        {
            if write_txn.open_table(push_tables.claims).is_ok() {
                write_txn.delete_table(push_tables.claims)?;
            }

            if write_txn.open_table(push_tables.retries).is_ok() {
                write_txn.delete_table(push_tables.retries)?;
            }

            if write_txn.open_table(offset_entry_table).is_ok() {
                write_txn.delete_table(offset_entry_table)?;
            }

            if write_txn.open_table(last_offset_table).is_ok() {
                write_txn.delete_table(last_offset_table)?;
            }

            if write_txn.open_table(queued_message_table).is_ok() {
                write_txn.delete_table(queued_message_table)?;
            }

            if write_txn.open_table(dead_letter_table).is_ok() {
                write_txn.delete_table(dead_letter_table)?;
            }
        }

        write_txn.commit()?;
        Ok(())
    }
}

#[async_trait]
impl NostrRepository for NostrDB {
    async fn current_offset(&self) -> Result<Timestamp> {
        let db_clone = self.db.clone();
        let table = self.last_offset_table;
        let res = spawn_blocking(move || Self::current_offset_sync(db_clone, table)).await??;
        Ok(res)
    }

    async fn is_processed(&self, event_id: &str) -> Result<bool> {
        let db_clone = self.db.clone();
        let table = self.offset_entry_table;
        let event_id_clone = event_id.to_owned();
        let res = spawn_blocking(move || Self::is_processed_sync(db_clone, table, event_id_clone))
            .await??;
        Ok(res)
    }

    async fn add_event(&self, data: NostrEventOffset) -> Result<()> {
        let db_clone = self.db.clone();
        let last_offset_table = self.last_offset_table;
        let entry_table = self.offset_entry_table;
        let res = spawn_blocking(move || {
            Self::add_event_sync(db_clone, entry_table, last_offset_table, data.into())
        })
        .await??;
        Ok(res)
    }

    async fn delete_repo(&self) -> Result<()> {
        let db_clone = self.db.clone();
        let last_offset_table = self.last_offset_table;
        let offset_entry_table = self.offset_entry_table;
        let queued_message_table = self.queued_message_table;
        let dead_letter_table = self.dead_letter_table;
        let push_tables = self.push_tables;
        spawn_blocking(move || {
            Self::delete_repo_sync(
                db_clone,
                offset_entry_table,
                last_offset_table,
                queued_message_table,
                dead_letter_table,
                push_tables,
            )
        })
        .await?
    }

    async fn record_push_receipt(&self, event_id: &str) -> Result<()> {
        let db = self.db.clone();
        let tables = self.push_tables;
        let id = event_id.to_owned();
        spawn_blocking(move || {
            let received = Self::get_push_claim_sync(db.clone(), tables, &id)?
                .is_some_and(|c| c.received_at.is_some());
            if !received {
                Self::update_push_claim_sync(db, tables, &id, |c| {
                    c.received_at.get_or_insert(Timestamp::now());
                    true
                })?;
            }
            Ok(())
        })
        .await?
    }

    async fn claim_push_event(&self, event_id: &str) -> Result<PushClaimState> {
        let db = self.db.clone();
        let tables = self.push_tables;
        let id = event_id.to_owned();
        spawn_blocking(move || Self::claim_push_event_sync(db, tables, &id)).await?
    }

    async fn renew_push_claim(&self, event_id: &str, owner: Uuid) -> Result<()> {
        let db = self.db.clone();
        let tables = self.push_tables;
        let id = event_id.to_owned();
        spawn_blocking(move || {
            Self::update_push_claim_sync(db, tables, &id, |c| {
                let held = c.completed_at.is_none() && c.owner == Some(owner);
                if held {
                    c.claimed_at = Some(Timestamp::now());
                }
                held
            })
        })
        .await??;
        Ok(())
    }

    async fn complete_push_claim(&self, event_id: &str, time: Option<Timestamp>) -> Result<()> {
        let db = self.db.clone();
        let tables = self.push_tables;
        let offset_entry_table = self.offset_entry_table;
        let last_offset_table = self.last_offset_table;
        let id = event_id.to_owned();
        spawn_blocking(move || {
            Self::complete_push_claim_sync(
                db,
                tables,
                offset_entry_table,
                last_offset_table,
                &id,
                time,
            )
        })
        .await?
    }

    async fn release_push_claim(&self, event_id: &str, owner: Uuid) -> Result<()> {
        let db = self.db.clone();
        let tables = self.push_tables;
        let id = event_id.to_owned();
        let claim = spawn_blocking(move || {
            Self::update_push_claim_sync(db, tables, &id, |c| {
                let held = c.completed_at.is_none() && c.owner == Some(owner);
                if held {
                    let now = Timestamp::now();
                    c.claimed_at = None;
                    c.owner = None;
                    c.attempts += 1;
                    if c.attempts >= PUSH_MAX_ATTEMPTS {
                        c.completed_at = Some(now);
                    } else {
                        c.retry_at = Some(Timestamp::from(
                            now.as_secs() + push_retry_delay(c.attempts),
                        ));
                    }
                }
                held
            })
        })
        .await??;
        if claim.completed_at.is_some() && claim.attempts >= PUSH_MAX_ATTEMPTS {
            tracing::error!(
                "Giving up on event {event_id} after {} failed reclaims",
                claim.attempts
            );
        }
        Ok(())
    }

    async fn due_push_retries(&self) -> Result<Vec<String>> {
        let db = self.db.clone();
        let tables = self.push_tables;
        spawn_blocking(move || Self::due_push_retries_sync(db, tables)).await?
    }

    async fn push_claim(&self, event_id: &str) -> Result<Option<PushClaim>> {
        let db = self.db.clone();
        let tables = self.push_tables;
        let id = event_id.to_owned();
        spawn_blocking(move || Self::get_push_claim_sync(db, tables, &id)).await?
    }

    async fn add_retry_message(&self, message: NostrQueuedMessage, max_retries: i32) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.queued_message_table;
        let keys = self.keys;
        let res = spawn_blocking(move || {
            Self::add_retry_message_sync(
                db_clone,
                table,
                keys,
                NostrQueuedMessageEntry::from(message, max_retries),
            )
        })
        .await??;
        Ok(res)
    }

    async fn get_retry_messages(&self, limit: u64) -> Result<Vec<NostrQueuedMessage>> {
        let db_clone = self.db.clone();
        let table = self.queued_message_table;
        let keys = self.keys;
        let res =
            spawn_blocking(move || Self::get_retry_messages_sync(db_clone, table, keys, limit))
                .await??;
        Ok(res.into_iter().map(|entry| entry.into()).collect())
    }

    async fn fail_retry(&self, id: &str) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.queued_message_table;
        let dead_letter_table = self.dead_letter_table;
        let keys = self.keys;
        let id_clone = id.to_owned();
        let res = spawn_blocking(move || {
            Self::fail_retry_sync(db_clone, table, dead_letter_table, keys, id_clone)
        })
        .await??;
        Ok(res)
    }

    async fn succeed_retry(&self, id: &str) -> Result<()> {
        let db_clone = self.db.clone();
        let table = self.queued_message_table;
        let id_clone = id.to_owned();
        let res =
            spawn_blocking(move || Self::succeed_retry_sync(db_clone, table, id_clone)).await??;
        Ok(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use redb::{Builder, backends::InMemoryBackend};

    fn test_keys() -> bitcoin::secp256k1::Keypair {
        bitcoin::secp256k1::Keypair::new_global(&mut bitcoin::secp256k1::rand::thread_rng())
    }

    fn get_db(wallet_id: &str) -> NostrDB {
        let in_mem = InMemoryBackend::new();
        let db = Arc::new(
            Builder::new()
                .create_with_backend(in_mem)
                .expect("can create in-memory redb"),
        );

        NostrDB::new(db, wallet_id, test_keys()).expect("can create NostrDB")
    }

    #[tokio::test]
    async fn corrupt_queue_row_does_not_hide_valid_messages() {
        let repo = get_db("w");
        repo.add_retry_message(
            NostrQueuedMessage {
                id: "good".to_string(),
                recipient: None,
                payload: "p".to_string(),
            },
            3,
        )
        .await
        .unwrap();
        let txn = repo.db.begin_write().unwrap();
        {
            let mut t = txn.open_table(repo.queued_message_table).unwrap();
            t.insert(b"zzz-bad".as_slice(), vec![0xff, 0x01]).unwrap();
        }
        txn.commit().unwrap();

        let msgs = repo.get_retry_messages(10).await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].id, "good");
    }

    fn offset(event_id: &str, time: u64, success: bool) -> NostrEventOffset {
        NostrEventOffset {
            event_id: event_id.to_string(),
            time: Timestamp::from(time),
            success,
        }
    }

    #[tokio::test]
    async fn test_current_offset_empty() {
        let repo = get_db("wallet-empty-offset");
        let current = repo.current_offset().await.expect("current_offset works");
        assert_eq!(current, Timestamp::zero());
    }

    #[tokio::test]
    async fn test_is_processed_missing_returns_false() {
        let repo = get_db("wallet-missing-event");
        let processed = repo
            .is_processed("missing-event-id")
            .await
            .expect("is_processed works");
        assert!(!processed);
    }

    #[tokio::test]
    async fn test_add_event_marks_event_as_processed() {
        let repo = get_db("wallet-processed");
        repo.add_event(offset("event-1", 100, true))
            .await
            .expect("add_event works");
        let processed = repo
            .is_processed("event-1")
            .await
            .expect("is_processed works");

        assert!(processed);
    }

    #[tokio::test]
    async fn test_add_event_does_not_mark_other_events_as_processed() {
        let repo = get_db("wallet-other-events");
        repo.add_event(offset("event-1", 100, true))
            .await
            .expect("add_event works");
        let processed = repo
            .is_processed("event-2")
            .await
            .expect("is_processed works");
        assert!(!processed);
    }

    #[tokio::test]
    async fn test_add_event_updates_current_offset() {
        let repo = get_db("wallet-updates-offset");
        repo.add_event(offset("event-1", 100, true))
            .await
            .expect("add_event works");
        let current = repo.current_offset().await.expect("current_offset works");
        assert_eq!(current, Timestamp::from(100));
    }

    #[tokio::test]
    async fn test_current_offset_keeps_highest_timestamp() {
        let repo = get_db("wallet-max-offset");
        repo.add_event(offset("event-1", 100, true))
            .await
            .expect("add_event event-1 works");
        repo.add_event(offset("event-2", 50, true))
            .await
            .expect("add_event event-2 works");
        repo.add_event(offset("event-3", 150, true))
            .await
            .expect("add_event event-3 works");
        let current = repo.current_offset().await.expect("current_offset works");
        assert_eq!(current, Timestamp::from(150));
    }

    #[tokio::test]
    async fn test_failed_event_is_still_processed_and_updates_offset() {
        let repo = get_db("wallet-failed-event");
        repo.add_event(offset("event-1", 100, true))
            .await
            .expect("add_event event-1 works");
        repo.add_event(offset("event-2", 200, false))
            .await
            .expect("add_event event-2 works");
        let processed = repo
            .is_processed("event-2")
            .await
            .expect("is_processed works");
        let current = repo.current_offset().await.expect("current_offset works");
        assert!(processed);
        assert_eq!(current, Timestamp::from(200));
    }

    #[tokio::test]
    async fn test_wallets_are_isolated() {
        let in_mem = InMemoryBackend::new();
        let db = Arc::new(
            Builder::new()
                .create_with_backend(in_mem)
                .expect("can create in-memory redb"),
        );

        let repo_a = NostrDB::new(db.clone(), "wallet-a", test_keys()).expect("can create repo a");
        let repo_b = NostrDB::new(db.clone(), "wallet-b", test_keys()).expect("can create repo b");
        repo_a
            .add_event(offset("event-1", 100, true))
            .await
            .expect("add_event repo a works");
        assert!(
            repo_a
                .is_processed("event-1")
                .await
                .expect("is_processed repo a works")
        );
        assert!(
            !repo_b
                .is_processed("event-1")
                .await
                .expect("is_processed repo b works")
        );
        assert_eq!(
            repo_a.current_offset().await.expect("repo a offset works"),
            Timestamp::from(100)
        );
        assert_eq!(
            repo_b.current_offset().await.expect("repo b offset works"),
            Timestamp::zero()
        );
    }

    async fn claim(repo: &NostrDB, id: &str) -> Uuid {
        match repo.claim_push_event(id).await.unwrap() {
            PushClaimState::Claimed(owner) => owner,
            other => panic!("expected a claim, got {other:?}"),
        }
    }

    fn rewrite(repo: &NostrDB, id: &str, update: impl FnOnce(&mut PushClaim)) {
        NostrDB::update_push_claim_sync(repo.db.clone(), repo.push_tables, id, |c| {
            update(c);
            true
        })
        .unwrap();
    }

    fn ago(secs: u64) -> Option<Timestamp> {
        Some(Timestamp::from(Timestamp::now().as_secs() - secs))
    }

    #[tokio::test]
    async fn push_claim_concurrent_claims_have_one_winner() {
        let repo = Arc::new(get_db("wallet-push-claim-race"));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let repo = repo.clone();
            handles.push(tokio::spawn(async move {
                repo.claim_push_event("event-1").await.expect("claim works")
            }));
        }
        let mut wins = 0;
        for h in handles {
            match h.await.expect("task joins") {
                PushClaimState::Claimed(_) => wins += 1,
                state => assert_eq!(state, PushClaimState::Held),
            }
        }
        assert_eq!(wins, 1);
    }

    #[tokio::test]
    async fn push_claim_receipt_is_separate_from_completion() {
        let repo = get_db("wallet-push-claim-receipt");
        repo.record_push_receipt("event-1").await.unwrap();
        let received = repo.push_claim("event-1").await.unwrap().unwrap();
        assert!(received.received_at.is_some());
        assert!(received.claimed_at.is_none());
        assert!(received.completed_at.is_none());

        claim(&repo, "event-1").await;
        repo.record_push_receipt("event-1").await.unwrap();
        assert_eq!(
            repo.claim_push_event("event-1").await.unwrap(),
            PushClaimState::Held
        );
        repo.complete_push_claim("event-1", None).await.unwrap();
        let done = repo.push_claim("event-1").await.unwrap().unwrap();
        assert_eq!(done.received_at, received.received_at);
        assert!(done.completed_at.is_some());
    }

    #[tokio::test]
    async fn push_claim_completed_event_is_never_claimed_again() {
        let repo = get_db("wallet-push-claim-done");
        let owner = claim(&repo, "event-1").await;
        repo.complete_push_claim("event-1", Some(Timestamp::from(700)))
            .await
            .unwrap();
        repo.release_push_claim("event-1", owner).await.unwrap();
        assert_eq!(
            repo.claim_push_event("event-1").await.unwrap(),
            PushClaimState::Done
        );
        assert!(repo.is_processed("event-1").await.unwrap());
        assert_eq!(repo.current_offset().await.unwrap(), Timestamp::from(700));
        assert!(repo.due_push_retries().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn push_claim_release_backs_off_then_allows_retry() {
        let repo = get_db("wallet-push-claim-release");
        let owner = claim(&repo, "event-1").await;
        repo.release_push_claim("event-1", owner).await.unwrap();
        assert_eq!(
            repo.claim_push_event("event-1").await.unwrap(),
            PushClaimState::Held
        );
        assert!(repo.due_push_retries().await.unwrap().is_empty());

        rewrite(&repo, "event-1", |c| c.retry_at = ago(1));
        assert_eq!(repo.due_push_retries().await.unwrap(), vec!["event-1"]);
        claim(&repo, "event-1").await;
    }

    #[tokio::test]
    async fn push_claim_gives_up_after_the_last_attempt() {
        let repo = get_db("wallet-push-claim-give-up");
        for attempt in 1..=PUSH_MAX_ATTEMPTS {
            let owner = claim(&repo, "event-1").await;
            repo.release_push_claim("event-1", owner).await.unwrap();
            let released = repo.push_claim("event-1").await.unwrap().unwrap();
            assert_eq!(released.attempts, attempt);
            assert_eq!(
                released.completed_at.is_some(),
                attempt == PUSH_MAX_ATTEMPTS
            );
            rewrite(&repo, "event-1", |c| {
                c.retry_at = c.retry_at.and(ago(1));
            });
        }
        assert_eq!(
            repo.claim_push_event("event-1").await.unwrap(),
            PushClaimState::Done
        );
        assert!(repo.due_push_retries().await.unwrap().is_empty());
    }

    #[test]
    fn push_retry_delay_doubles_up_to_the_cap() {
        assert_eq!(push_retry_delay(1), PUSH_RETRY_BASE_SECS);
        assert_eq!(push_retry_delay(2), 2 * PUSH_RETRY_BASE_SECS);
        assert_eq!(push_retry_delay(PUSH_MAX_ATTEMPTS), PUSH_RETRY_MAX_SECS);
        assert_eq!(push_retry_delay(u32::MAX), PUSH_RETRY_MAX_SECS);
    }

    #[tokio::test]
    async fn push_claim_of_a_dead_run_is_reclaimable_after_the_lease() {
        let repo = get_db("wallet-push-claim-lease");
        let dead = claim(&repo, "event-1").await;
        rewrite(&repo, "event-1", |c| {
            c.claimed_at = ago(PUSH_CLAIM_LEASE_SECS)
        });
        let live = claim(&repo, "event-1").await;

        repo.renew_push_claim("event-1", dead).await.unwrap();
        repo.release_push_claim("event-1", dead).await.unwrap();
        let held = repo.push_claim("event-1").await.unwrap().unwrap();
        assert_eq!(held.owner, Some(live));
        assert_eq!(held.attempts, 0);
        assert_eq!(
            repo.claim_push_event("event-1").await.unwrap(),
            PushClaimState::Held
        );
    }

    #[tokio::test]
    async fn push_claim_renewal_keeps_a_slow_holder_ahead_of_the_lease() {
        let repo = get_db("wallet-push-claim-renew");
        let owner = claim(&repo, "event-1").await;
        rewrite(&repo, "event-1", |c| {
            c.claimed_at = ago(PUSH_CLAIM_LEASE_SECS - 10)
        });
        repo.renew_push_claim("event-1", owner).await.unwrap();
        rewrite(&repo, "event-1", |c| {
            c.claimed_at = c.claimed_at.map(|t| Timestamp::from(t.as_secs() - 20))
        });
        assert_eq!(
            repo.claim_push_event("event-1").await.unwrap(),
            PushClaimState::Held
        );
    }

    // Retry Queue Tests
    fn queued_message(id: &str, recipient: Option<&str>, payload: &str) -> NostrQueuedMessage {
        NostrQueuedMessage {
            id: id.to_string(),
            recipient: recipient.map(|s| s.to_string()),
            payload: payload.to_string(),
        }
    }

    fn read_queued_entry(repo: &NostrDB, id: &str) -> Option<NostrQueuedMessageEntry> {
        let read_txn = repo.db.begin_read().expect("can begin read txn");
        let table = read_txn
            .open_table(repo.queued_message_table)
            .expect("queued message table exists");

        table
            .get(id.as_bytes())
            .expect("can read queued message")
            .map(|value| {
                decode_queued_message(value.value().as_slice(), &repo.keys)
                    .expect("can deserialize queued message")
            })
    }

    fn read_dead_letter_entry(repo: &NostrDB, id: &str) -> Option<NostrQueuedMessageEntry> {
        let read_txn = repo.db.begin_read().expect("can begin read txn");
        let table = read_txn
            .open_table(repo.dead_letter_table)
            .expect("dead letter table exists");

        table
            .get(id.as_bytes())
            .expect("can read dead letter message")
            .map(|value| {
                decode_queued_message(value.value().as_slice(), &repo.keys)
                    .expect("can deserialize dead letter message")
            })
    }

    #[tokio::test]
    async fn test_add_retry_message_can_be_retrieved() {
        let repo = get_db("wallet-retry-add");

        repo.add_retry_message(queued_message("msg-1", Some("recipient-1"), "payload-1"), 3)
            .await
            .expect("add_retry_message works");

        let messages = repo
            .get_retry_messages(10)
            .await
            .expect("get_retry_messages works");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, "msg-1");
        assert_eq!(messages[0].recipient.as_deref(), Some("recipient-1"));
        assert_eq!(messages[0].payload, "payload-1");
    }

    #[tokio::test]
    async fn test_get_retry_messages_respects_limit() {
        let repo = get_db("wallet-retry-limit");

        repo.add_retry_message(queued_message("msg-1", None, "payload-1"), 3)
            .await
            .expect("add msg-1 works");
        repo.add_retry_message(queued_message("msg-2", None, "payload-2"), 3)
            .await
            .expect("add msg-2 works");

        let messages = repo
            .get_retry_messages(1)
            .await
            .expect("get_retry_messages works");

        assert_eq!(messages.len(), 1);
    }

    #[tokio::test]
    async fn test_get_retry_messages_locks_messages_until_timeout() {
        let repo = get_db("wallet-retry-lock");

        repo.add_retry_message(queued_message("msg-1", None, "payload-1"), 3)
            .await
            .expect("add_retry_message works");

        let first = repo
            .get_retry_messages(10)
            .await
            .expect("first get_retry_messages works");
        let second = repo
            .get_retry_messages(10)
            .await
            .expect("second get_retry_messages works");

        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, "msg-1");
        assert!(second.is_empty());
    }

    #[tokio::test]
    async fn test_fail_retry_keeps_message_before_max_retries() {
        let repo = get_db("wallet-retry-fail-keeps");

        repo.add_retry_message(queued_message("msg-1", None, "payload-1"), 3)
            .await
            .expect("add_retry_message works");

        let _ = repo
            .get_retry_messages(10)
            .await
            .expect("get_retry_messages works");

        repo.fail_retry("msg-1").await.expect("fail_retry works");

        let entry = read_queued_entry(&repo, "msg-1").expect("message remains queued");
        assert_eq!(entry.num_retries, 1);
        assert_eq!(entry.max_retries, 3);
        assert!(entry.last_try > time::OffsetDateTime::from_unix_timestamp(0).expect("valid"));
        assert_eq!(
            entry.processing_started_at,
            time::OffsetDateTime::from_unix_timestamp(0).expect("valid")
        );

        let messages = repo
            .get_retry_messages(10)
            .await
            .expect("get_retry_messages works after fail");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, "msg-1");
    }

    #[tokio::test]
    async fn test_fail_retry_moves_message_to_dead_letter_at_max_retries() {
        let repo = get_db("wallet-retry-dead-letter");

        repo.add_retry_message(queued_message("msg-1", None, "payload-1"), 1)
            .await
            .expect("add_retry_message works");

        repo.fail_retry("msg-1").await.expect("fail_retry works");

        assert!(read_queued_entry(&repo, "msg-1").is_none());

        let dead_letter =
            read_dead_letter_entry(&repo, "msg-1").expect("message moved to dead letter table");

        assert_eq!(dead_letter.id, "msg-1");
        assert_eq!(dead_letter.payload, "payload-1");
        assert_eq!(dead_letter.num_retries, 1);
        assert_eq!(dead_letter.max_retries, 1);
    }

    #[tokio::test]
    async fn test_succeed_retry_removes_message_from_queue() {
        let repo = get_db("wallet-retry-success");

        repo.add_retry_message(queued_message("msg-1", None, "payload-1"), 3)
            .await
            .expect("add_retry_message works");

        repo.succeed_retry("msg-1")
            .await
            .expect("succeed_retry works");

        let messages = repo
            .get_retry_messages(10)
            .await
            .expect("get_retry_messages works");

        assert!(messages.is_empty());
        assert!(read_queued_entry(&repo, "msg-1").is_none());
    }
}
