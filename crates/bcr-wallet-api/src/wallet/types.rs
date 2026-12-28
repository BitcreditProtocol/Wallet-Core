use bcr_common::{
    cashu::{self, CurrencyUnit},
    core::NodeId,
    ecash,
    wire::common as wire_common,
};
use bcr_wallet_core::types::{Transaction, TransactionFees, WalletBeta};
use bitcoin::secp256k1;
use nostr::{event::EventId, types::RelayUrl};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct SwapConfig {
    pub expiry: time::Duration,
    pub alpha_pk: secp256k1::PublicKey,
    pub transaction: Option<Transaction>,
}

/// What exchanging one pocket's migration journal at the substitute achieved.
#[derive(Debug, Default)]
pub struct JournalExchange {
    pub ys: Vec<cashu::PublicKey>,
    pub proofs: Vec<cashu::Proof>,
    pub unexchanged: usize,
    /// Whether the substitute may hold a proof it did not answer for
    pub maybe_received: bool,
}

#[derive(Debug, Clone)]
pub enum WalletPaymentType {
    OnChain,
    Token,
    PaymentRequest {
        node_id: NodeId,
        payment_request_id: Option<Uuid>,
    },
}

pub struct PayReference {
    pub request_id: Uuid,
    pub unit: CurrencyUnit,
    pub fees: TransactionFees,
    pub ptype: WalletPaymentType,
    pub memo: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct WalletBalance {
    pub debit: cashu::Amount,
    pub credit: cashu::Amount,
    pub total: cashu::Amount,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WalletBalances {
    default_unit: CurrencyUnit,
    by_unit: BTreeMap<CurrencyUnit, WalletBalance>,
}

impl WalletBalances {
    pub(crate) fn new(
        default_unit: CurrencyUnit,
        by_unit: BTreeMap<CurrencyUnit, WalletBalance>,
    ) -> Self {
        assert!(
            by_unit.contains_key(&default_unit),
            "default unit not in the map"
        );

        Self {
            default_unit,
            by_unit,
        }
    }

    pub fn default_unit(&self) -> &CurrencyUnit {
        &self.default_unit
    }

    pub fn default_balance(&self) -> &WalletBalance {
        &self.by_unit[&self.default_unit]
    }

    pub fn by_unit(&self) -> &BTreeMap<CurrencyUnit, WalletBalance> {
        &self.by_unit
    }
}

#[derive(Debug, Clone)]
pub struct WalletDetailedBalanceEntry {
    pub kid: ecash::Id,
    pub unit: CurrencyUnit,
    pub final_expiry: Option<u64>,
    pub amount: cashu::Amount,
}

#[derive(Debug, Clone)]
pub struct WalletProtestResult {
    pub status: wire_common::ProtestStatus,
    pub result: Option<(cashu::Amount, Vec<cashu::PublicKey>)>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WalletInfo {
    pub name: String,
    pub node_id: NodeId,
    pub network: bitcoin::Network,
    pub default_mint_url: url::Url,
    pub nostr_relays: Vec<RelayUrl>,
    pub betas: Vec<WalletBeta>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncedItem {
    Transaction {
        id: Uuid,
        payment_type: bcr_wallet_core::types::PaymentType,
    },
    PaymentRequest {
        id: Uuid,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub transactions: Vec<(EventId, Uuid, bcr_wallet_core::types::PaymentType)>,
    pub payment_requests: Vec<(EventId, Uuid)>,
    pub timed_out: bool,
    pub failed_wallets: Vec<String>,
}

impl SyncReport {
    pub fn merge(mut self, other: Self) -> Self {
        self.transactions.extend(other.transactions);
        self.payment_requests.extend(other.payment_requests);
        self.timed_out |= other.timed_out;
        self.failed_wallets.extend(other.failed_wallets);
        self
    }

    pub fn push(&mut self, event_id: EventId, item: SyncedItem) {
        match item {
            SyncedItem::Transaction { id, payment_type } => {
                self.transactions.push((event_id, id, payment_type))
            }
            SyncedItem::PaymentRequest { id } => self.payment_requests.push((event_id, id)),
        }
    }
}
