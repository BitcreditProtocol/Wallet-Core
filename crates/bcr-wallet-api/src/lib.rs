use crate::config::{AppStateConfig, CreateWalletConfig};
use crate::events::EventBus;
pub use crate::events::{WalletEvent, WalletEventKind};
pub use crate::external::mint::MintTimeouts;
use crate::external::mint::{ClowderMintConnector, HttpClientExt};
use crate::wallet::api::WalletApi;
use crate::wallet::types::WalletBalances;
pub use crate::wallet::types::{
    SyncReport, WalletBalance, WalletDetailedBalanceEntry, WalletInfo, WalletProtestResult,
};
use bcr_common::core::NodeId;
use bcr_common::ecash;
use bcr_common::{
    cashu::{self, CurrencyUnit},
    wallet::Token,
};
use bcr_wallet_core::contact::Contact;
use bcr_wallet_core::email::Email;
use bcr_wallet_core::name::Name;
use bcr_wallet_core::types::{
    self, BtcTxStatus, ListTransactionsResult, MeltEstimation, MintSummary, PaymentRequest,
    PaymentRequestDirection, PaymentRequestState, PaymentResultCallback, PaymentSummary,
    PendingPaymentSubscriptionCallback, Seed, Transaction, TransactionCursor, TransactionFilters,
    TransactionSort, WalletConfig,
};
use bcr_wallet_core::util::{
    build_wallet_id, keypair_from_mnemonic, keypair_from_seed, seed_from_mnemonic,
};
use bcr_wallet_persistence::ContactStoreApi;
use bcr_wallet_persistence::redb::{
    Database, build_pocket_dbs, build_pursedbs, build_wallet_dbs, create_db,
};
use bcr_wallet_transport::NostrEventChannel;
use bcr_wallet_transport::nostr;
use error::{Error, Result};
use std::sync::atomic::Ordering;
use std::{
    collections::{BTreeMap, HashMap},
    str::FromStr,
    sync::Arc,
};
use tokio::sync::RwLock;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub mod config;
pub mod error;
mod events;
mod external;
mod pocket;
mod purse;
mod wallet;

pub struct AppState {
    purse: Arc<purse::Purse<wallet::Wallet>>,
    db: Arc<Database>,
    cfg: AppStateConfig,
    btc_cl: Arc<external::bitcoin::BitcoinClient>,
}

impl AppState {
    pub const DB_VERSION: u32 = 1;
    pub const MINT_THRESHOLD_SAT: u64 = 2000;
    pub const MELT_THRESHOLD_SAT: u64 = 546;

    pub async fn initialize(cfg: AppStateConfig) -> Result<Self> {
        let appstate = Self::open(cfg, None).await?;
        for wallet_id in appstate.get_purse().ids().await {
            let wallet = appstate.get_wallet(&wallet_id).await?;
            // start nostr event listener after initialization
            wallet.read().await.start_nostr_listener(None).await;
        }
        Ok(appstate)
    }

    pub async fn open(cfg: AppStateConfig, deadline: Option<tokio::time::Instant>) -> Result<Self> {
        init_crypto_provider();
        tracing::debug!("Initializing API");

        // Open Database file - only allowed to do once!
        let db = Arc::new(create_db(&cfg.db_path)?);

        let (pursedb, contactdbs) = build_pursedbs(AppState::DB_VERSION, db.clone()).await?;
        let contact_repos: HashMap<bitcoin::Network, Arc<dyn ContactStoreApi>> = contactdbs
            .into_iter()
            .map(|(network, db)| (network, db as Arc<dyn ContactStoreApi>))
            .collect();

        let purse = purse::Purse::new(pursedb, contact_repos).await?;
        let btc_cl = Arc::new(external::bitcoin::BitcoinClient::new(
            cfg.esplora_base_urls.clone(),
        ));
        let mut appstate = Self {
            purse: Arc::new(purse),
            db,
            cfg,
            btc_cl,
        };
        appstate.load_wallets(deadline).await?;
        Ok(appstate)
    }

    async fn load_wallets(&mut self, deadline: Option<tokio::time::Instant>) -> Result<()> {
        tracing::debug!("AppState::load_wallets()");

        let purse = self.get_purse();
        let db = self.get_db();
        let w_ids = purse.list_wallets().await?;
        for wid in w_ids.iter() {
            tracing::debug!("Loading wallet with id: {wid}");
            let mut w_cfg = purse.load_wallet_config(wid).await?;
            let Some(mnemonic) = self.cfg.mnemonics.get(wid) else {
                return Err(Error::MnemonicNotFound(wid.to_owned()));
            };
            let seed = seed_from_mnemonic(mnemonic);
            let keypair = keypair_from_seed(seed);

            let client = HttpClientExt::new(w_cfg.mint.clone(), self.cfg.mint_timeouts);
            let nostr_cl =
                Arc::new(nostr::Client::new(&keypair, w_cfg.nostr_relays.clone()).await?);

            // Attempt to fetch clowder id/betas/keyset infos and fall back to saved ones
            let mint_timeouts = self.cfg.mint_timeouts;
            let refresh = async {
                match client.get_clowder_id().await {
                    Ok(cid) => {
                        w_cfg.clowder_id = cid;
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Could not fetch clowder_id while loading wallets - falling back to config {}: {e}",
                            &w_cfg.clowder_id.to_string()
                        );
                    }
                };
                match client.get_mint_keysets().await {
                    Ok(ks) => {
                        w_cfg.mint_keyset_infos = ks.into_iter().map(|k| (k.id, k)).collect();
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Could not fetch mint keysets while loading wallets - falling back to config {:?}: {e}",
                            &w_cfg.mint_keyset_infos
                        );
                    }
                };
                match client.get_clowder_betas().await {
                    Ok(betas) => {
                        w_cfg.betas = betas
                            .into_iter()
                            .filter(|b| b.clowder_id != w_cfg.clowder_id)
                            .map(Into::into)
                            .collect();
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Could not fetch betas while loading wallets - falling back to config {:?}: {e}",
                            &w_cfg
                                .betas
                                .iter()
                                .map(|b| b.url.to_string())
                                .collect::<Vec<String>>()
                        );
                    }
                };
                w_cfg.betas = wallet::util::identify_betas(
                    w_cfg.clowder_id,
                    w_cfg.betas.clone(),
                    &move |url| Arc::new(HttpClientExt::new(url, mint_timeouts)),
                )
                .await;
            };
            if wallet::within(deadline, refresh).await.is_none() {
                tracing::warn!(
                    "Could not refresh wallet {wid} from its mint in time - falling back to config"
                );
            }

            let network = w_cfg.network;
            let wallet = build_wallet(
                w_cfg,
                client,
                Self::DB_VERSION,
                self.cfg.swap_expiry,
                self.cfg.mint_timeouts,
                db.clone(),
                purse.get_contact_repo(network),
                seed,
                nostr_cl,
                purse.events.clone(),
            )
            .await?;

            purse.add_wallet(wallet).await?;
        }
        Ok(())
    }

    async fn get_wallet(&self, wallet_id: &str) -> Result<Arc<RwLock<wallet::Wallet>>> {
        let purse = self.get_purse();
        purse
            .get_wallet(wallet_id)
            .await
            .ok_or(Error::WalletNotFound(wallet_id.to_owned()))
    }

    async fn held_wallet(&self, wallet_id: &str) -> Result<purse::HeldWallet<wallet::Wallet>> {
        self.get_purse()
            .hold_wallet(wallet_id)
            .await
            .ok_or(Error::WalletNotFound(wallet_id.to_owned()))
    }

    fn get_purse(&self) -> Arc<purse::Purse<wallet::Wallet>> {
        self.purse.clone()
    }

    fn get_db(&self) -> Arc<Database> {
        self.db.clone()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<WalletEvent> {
        self.purse.events.subscribe()
    }

    //////////////////////////////////////////////////// Purse-Level API methods
    pub async fn purse_wallets_nostr_connected(&self) -> HashMap<String, bool> {
        tracing::debug!("purse_wallets_nostr_connected");
        let purse = self.get_purse();
        purse.wallets_nostr_connected().await
    }

    pub async fn purse_wallets_ids(&self) -> Result<Vec<String>> {
        tracing::debug!("get_wallet_ids");
        let purse = self.get_purse();
        Ok(purse.ids().await)
    }

    pub async fn purse_add_wallet(&self, cfg: CreateWalletConfig) -> Result<String> {
        tracing::debug!(
            "Adding a new wallet for mint {}, {}",
            cfg.name,
            cfg.default_mint_url
        );
        let purse = self.get_purse();

        self.validate_add_wallet(&cfg).await?;
        let network = cfg.network;
        let wallet = create_new_wallet(
            cfg,
            AppState::DB_VERSION,
            self.cfg.swap_expiry,
            self.cfg.mint_timeouts,
            self.get_db(),
            purse.get_contact_repo(network),
            purse.events.clone(),
        )
        .await?;

        let id = purse.add_wallet(wallet.clone()).await?;
        // start nostr event listener after initialization
        wallet.read().await.start_nostr_listener(None).await;

        Ok(id)
    }

    pub async fn purse_restore_wallet(&self, cfg: CreateWalletConfig) -> Result<String> {
        tracing::debug!(
            "Restoring a new wallet for mint {}, {}",
            cfg.name,
            cfg.default_mint_url
        );
        let purse = self.get_purse();

        let network = cfg.network;
        self.validate_add_wallet(&cfg).await?;
        let wallet = create_new_wallet(
            cfg,
            AppState::DB_VERSION,
            self.cfg.swap_expiry,
            self.cfg.mint_timeouts,
            self.get_db(),
            purse.get_contact_repo(network),
            purse.events.clone(),
        )
        .await?;
        let summary = wallet.read().await.restore_local_proofs().await?;

        let id = purse.add_wallet(wallet.clone()).await?;
        // start nostr event listener after initialization
        wallet.read().await.start_nostr_listener(None).await;
        tracing::debug!("Wallet restored successfully: {summary:?}");
        Ok(id)
    }

    async fn validate_add_wallet(&self, cfg: &CreateWalletConfig) -> Result<()> {
        if self
            .purse
            .names_by_network(cfg.network)
            .await
            .contains(&cfg.name)
        {
            return Err(Error::WalletUniqueName(cfg.name.clone(), cfg.network));
        }

        let seed = seed_from_mnemonic(&cfg.mnemonic);
        let wallet_id = build_wallet_id(&seed, cfg.network);
        let existing_wallet_ids = self.purse.ids().await;
        if existing_wallet_ids.contains(&wallet_id) {
            return Err(Error::WalletUniqueId(wallet_id));
        }

        Ok(())
    }

    pub async fn purse_delete_wallet(&self, wallet_id: String) -> Result<()> {
        tracing::debug!("delete wallet {wallet_id}");
        let purse = self.get_purse();
        purse.delete_wallet(&wallet_id).await?;
        Ok(())
    }

    pub async fn purse_migrate_rabid(&self) -> Result<HashMap<String, url::Url>> {
        tracing::debug!("purse_migrate_rabid");

        let purse = self.get_purse();
        let migrated = purse.migrate_rabid_wallets().await?;

        Ok(migrated)
    }

    pub async fn purse_add_contact(
        &self,
        bitcoin_network: String,
        node_id: Option<String>,
        email: Option<String>,
        name: Option<String>,
        company: Option<String>,
    ) -> Result<Uuid> {
        let parsed_network = bitcoin::Network::from_str(&bitcoin_network)
            .map_err(|_| Error::InvalidBitcoinNetwork(bitcoin_network))?;
        let node_id = node_id.map(|n| NodeId::from_str(&n)).transpose()?;
        let name = name.map(|n| Name::from_str(&n)).transpose()?;
        let company = company.map(|c| Name::from_str(&c)).transpose()?;
        let email = email.map(|e| Email::from_str(&e)).transpose()?;
        let purse = self.get_purse();
        let id = purse
            .add_contact(parsed_network, node_id, email, name, company)
            .await?;
        Ok(id)
    }

    pub async fn purse_edit_contact(
        &self,
        bitcoin_network: String,
        contact_id: String,
        node_id: Option<String>,
        email: Option<String>,
        name: Option<String>,
        company: Option<String>,
    ) -> Result<()> {
        let parsed_network = bitcoin::Network::from_str(&bitcoin_network)
            .map_err(|_| Error::InvalidBitcoinNetwork(bitcoin_network))?;
        let contact_id = Uuid::from_str(&contact_id)?;
        let node_id = node_id
            .map(|node_id| NodeId::from_str(&node_id))
            .transpose()?;
        let email = email.map(|email| Email::from_str(&email)).transpose()?;
        let name = name.map(|name| Name::from_str(&name)).transpose()?;
        let company = company
            .map(|company| Name::from_str(&company))
            .transpose()?;
        let purse = self.get_purse();
        purse
            .edit_contact(parsed_network, contact_id, node_id, email, name, company)
            .await?;
        Ok(())
    }

    pub async fn purse_delete_contact(
        &self,
        bitcoin_network: String,
        contact_id: String,
    ) -> Result<()> {
        let parsed_network = bitcoin::Network::from_str(&bitcoin_network)
            .map_err(|_| Error::InvalidBitcoinNetwork(bitcoin_network))?;
        let contact_id = Uuid::from_str(&contact_id)?;
        let purse = self.get_purse();
        purse.delete_contact(parsed_network, contact_id).await?;
        Ok(())
    }

    pub async fn purse_get_contact(
        &self,
        bitcoin_network: String,
        contact_id: String,
    ) -> Result<Contact> {
        let parsed_network = bitcoin::Network::from_str(&bitcoin_network)
            .map_err(|_| Error::InvalidBitcoinNetwork(bitcoin_network))?;
        let contact_id = Uuid::from_str(&contact_id)?;
        let purse = self.get_purse();
        match purse.get_contact(parsed_network, contact_id).await? {
            Some(c) => Ok(c),
            None => Err(Error::ContactNotFound(contact_id.to_string())),
        }
    }

    pub async fn purse_list_contacts(
        &self,
        bitcoin_network: String,
        search_term: Option<String>,
    ) -> Result<Vec<Contact>> {
        let parsed_network = bitcoin::Network::from_str(&bitcoin_network)
            .map_err(|_| Error::InvalidBitcoinNetwork(bitcoin_network))?;
        let purse = self.get_purse();
        let contacts = purse.list_contacts(parsed_network, search_term).await?;
        Ok(contacts)
    }

    ////////////////////////////////////////////////////  Wallet-Level API methods
    pub async fn wallet_info(&self, wallet_id: String) -> Result<WalletInfo> {
        tracing::debug!("info for wallet {wallet_id}");

        let wallet = self.get_wallet(&wallet_id).await?;
        Ok(wallet.read().await.info())
    }

    pub async fn wallet_node_id(&self, wallet_id: String) -> Result<NodeId> {
        tracing::debug!("node_id for wallet {wallet_id}");

        let wallet = self.get_wallet(&wallet_id).await?;
        Ok(wallet.read().await.node_id())
    }

    pub async fn wallet_name(&self, wallet_id: String) -> Result<String> {
        tracing::debug!("name for wallet {wallet_id}");

        let wallet = self.get_wallet(&wallet_id).await?;
        Ok(wallet.read().await.name())
    }

    pub async fn wallet_rename(&self, wallet_id: String, new_name: String) -> Result<()> {
        tracing::debug!("rename for wallet {wallet_id} to {new_name}");

        let purse = self.get_purse();
        purse.rename_wallet(&wallet_id, new_name).await?;

        Ok(())
    }

    pub async fn wallet_mint_url(&self, wallet_id: String) -> Result<String> {
        tracing::debug!("mint_url for wallet {wallet_id}");
        let wallet = self.get_wallet(&wallet_id).await?;
        Ok(wallet.read().await.mint_url().to_string())
    }

    pub async fn wallet_currency_unit(&self, wallet_id: String) -> Result<WalletCurrencyUnit> {
        tracing::debug!("wallet_currency_unit({wallet_id})");
        let wallet = self.get_wallet(&wallet_id).await?;
        Ok(WalletCurrencyUnit {
            unit: wallet.read().await.unit().to_string(),
        })
    }

    pub async fn wallet_balance(&self, wallet_id: String) -> Result<WalletBalances> {
        tracing::debug!("wallet_balance({wallet_id})");

        self.get_purse()
            .wallet_balance(&wallet_id)
            .await
            .ok_or(Error::WalletNotFound(wallet_id))?
    }

    pub async fn wallet_receive_token(&self, wallet_id: String, token: String) -> Result<Uuid> {
        let tstamp = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        tracing::debug!("wallet_receive({wallet_id}, {tstamp})");

        let token = is_valid_token(&token)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        let tx_id = wallet.read().await.receive_token(token, tstamp).await?;
        Ok(tx_id)
    }

    pub async fn wallet_mint_is_rabid(&self, wallet_id: String) -> Result<bool> {
        tracing::debug!("wallet_is_rabid({wallet_id})");
        let wallet = self.get_wallet(&wallet_id).await?;
        let is_rabid = wallet.read().await.is_wallet_mint_rabid().await?;
        Ok(is_rabid)
    }

    pub async fn wallet_mint_is_offline(&self, wallet_id: String) -> Result<bool> {
        tracing::debug!("wallet_is_offline({wallet_id})");
        let wallet = self.get_wallet(&wallet_id).await?;
        let is_offline = wallet.read().await.is_wallet_mint_offline().await?;
        Ok(is_offline)
    }

    pub async fn wallet_prepare_pay_by_token(
        &self,
        wallet_id: String,
        amount: u64,
        unit: Option<CurrencyUnit>,
        description: Option<String>,
    ) -> Result<PaymentSummary> {
        tracing::debug!(
            "wallet_prepare_pay_by_token({wallet_id}, {amount}, {unit:?}, {description:?})"
        );
        let amount = cashu::Amount::from(amount);
        let wallet = self.held_wallet(&wallet_id).await?;
        let unit = wallet.read().await.unit_or_default(unit);

        let summary = wallet
            .read()
            .await
            .prepare_pay_by_token(amount, unit, description)
            .await?;

        Ok(summary)
    }

    pub async fn wallet_pay_by_token(
        &self,
        wallet_id: String,
        rid: String,
    ) -> Result<CreatedToken> {
        let tstamp = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        tracing::debug!("wallet_pay_by_token({wallet_id}, {rid}, {tstamp})");
        let p_id = Uuid::from_str(&rid)?;

        let wallet = self.held_wallet(&wallet_id).await?;
        let (tx_id, token) = wallet.read().await.pay(p_id, tstamp).await?;

        Ok(CreatedToken {
            tx_id,
            token: token.expect("pay by token returns a token"),
        })
    }

    pub async fn wallet_prepare_pay_to_contact(
        &self,
        wallet_id: String,
        contact_id: String,
        amount: u64,
        unit: Option<CurrencyUnit>,
        description: Option<String>,
    ) -> Result<PaymentSummary> {
        tracing::debug!(
            "wallet_prepare_pay_to_contact({wallet_id}, {contact_id}, {amount}, {unit:?}, {description:?})"
        );
        let amount = cashu::Amount::from(amount);
        let wallet = self.held_wallet(&wallet_id).await?;
        let unit = wallet.read().await.unit_or_default(unit);
        let contact_id = Uuid::from_str(&contact_id)?;

        let summary = wallet
            .read()
            .await
            .prepare_pay_to_contact(contact_id, amount, unit, description)
            .await?;

        Ok(summary)
    }

    pub async fn wallet_pay_to_contact(&self, wallet_id: String, rid: String) -> Result<Uuid> {
        let tstamp = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        tracing::debug!("wallet_pay_to_contact({wallet_id}, {rid}, {tstamp})");
        let p_id = Uuid::from_str(&rid)?;

        let wallet = self.held_wallet(&wallet_id).await?;
        let (tx_id, _) = wallet.read().await.pay(p_id, tstamp).await?;

        Ok(tx_id)
    }

    pub async fn wallet_prepare_pay_to_node_id(
        &self,
        wallet_id: String,
        node_id: String,
        amount: u64,
        unit: Option<CurrencyUnit>,
        description: Option<String>,
    ) -> Result<PaymentSummary> {
        tracing::debug!(
            "wallet_prepare_pay_to_node_id({wallet_id}, {node_id}, {amount}, {unit:?}, {description:?})"
        );
        let amount = cashu::Amount::from(amount);
        let wallet = self.held_wallet(&wallet_id).await?;
        let unit = wallet.read().await.unit_or_default(unit);
        let node_id = NodeId::from_str(&node_id)?;

        let summary = wallet
            .read()
            .await
            .prepare_pay_to_node_id(node_id, amount, unit, description)
            .await?;

        Ok(summary)
    }

    pub async fn wallet_pay_to_node_id(&self, wallet_id: String, rid: String) -> Result<Uuid> {
        let tstamp = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        tracing::debug!("wallet_pay_to_node_id({wallet_id}, {rid}, {tstamp})");
        let p_id = Uuid::from_str(&rid)?;

        let wallet = self.held_wallet(&wallet_id).await?;
        let (tx_id, _) = wallet.read().await.pay(p_id, tstamp).await?;

        Ok(tx_id)
    }

    pub async fn wallet_create_shareable_remote_payment_request(
        &self,
        wallet_id: String,
        amount: u64,
        unit: Option<CurrencyUnit>,
        description: Option<String>,
    ) -> Result<(String, String)> {
        tracing::debug!(
            "wallet_create_shareable_remote_payment_request({wallet_id}, {amount}, {unit:?}, {description:?})"
        );
        let amount = cashu::Amount::from(amount);
        let wallet = self.held_wallet(&wallet_id).await?;
        let unit = wallet.read().await.unit_or_default(unit);
        let (payment_request_id, payment_request) = wallet
            .read()
            .await
            .create_shareable_remote_payment_request(amount, unit, description)
            .await?;
        Ok((payment_request_id.to_string(), payment_request))
    }

    pub async fn wallet_prepare_pay_shared_payment_request(
        &self,
        wallet_id: String,
        payment_req: String,
    ) -> Result<PaymentSummary> {
        tracing::debug!("wallet_prepare_pay_shared_payment_request({wallet_id}, {payment_req})");
        let wallet = self.held_wallet(&wallet_id).await?;
        let summary = wallet
            .read()
            .await
            .prepare_pay_shared_payment_request(payment_req)
            .await?;
        Ok(summary)
    }

    pub async fn wallet_pay_shared_payment_request(
        &self,
        wallet_id: String,
        rid: String,
    ) -> Result<Uuid> {
        tracing::debug!("wallet_pay_shared_payment_request({wallet_id}, {rid})");
        let tstamp = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        let p_id = Uuid::from_str(&rid)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        let (tx_id, _) = wallet.read().await.pay(p_id, tstamp).await?;
        Ok(tx_id)
    }

    pub async fn wallet_request_payment_from_contact(
        &self,
        wallet_id: String,
        contact_id: String,
        amount: u64,
        unit: Option<CurrencyUnit>,
        description: Option<String>,
        deadline: Option<u64>,
    ) -> Result<Uuid> {
        tracing::debug!(
            "wallet_request_payment_from_contact({wallet_id}, {contact_id}, {amount}, {unit:?}, {description:?}, {deadline:?})"
        );
        let contact_id = Uuid::from_str(&contact_id)?;
        let amount = cashu::Amount::from(amount);
        let wallet = self.held_wallet(&wallet_id).await?;
        let unit = wallet.read().await.unit_or_default(unit);
        let payment_req_id = wallet
            .read()
            .await
            .request_payment_from_contact(contact_id, amount, unit, description, deadline)
            .await?;
        Ok(payment_req_id)
    }

    pub async fn wallet_request_payment_from_node_id(
        &self,
        wallet_id: String,
        node_id: String,
        amount: u64,
        unit: Option<CurrencyUnit>,
        description: Option<String>,
        deadline: Option<u64>,
    ) -> Result<Uuid> {
        tracing::debug!(
            "wallet_request_payment_from_node_id({wallet_id}, {node_id}, {amount}, {unit:?}, {description:?}, {deadline:?})"
        );
        let node_id = NodeId::from_str(&node_id)?;
        let amount = cashu::Amount::from(amount);
        let wallet = self.held_wallet(&wallet_id).await?;
        let unit = wallet.read().await.unit_or_default(unit);
        let payment_req_id = wallet
            .read()
            .await
            .request_payment_from_node_id(node_id, amount, unit, description, deadline)
            .await?;
        Ok(payment_req_id)
    }

    pub async fn wallet_subscribe_to_payment_requests(
        &self,
        wallet_id: String,
        cancel_token: CancellationToken,
        item_callback: PendingPaymentSubscriptionCallback,
    ) -> Result<()> {
        tracing::debug!("wallet_subscribe_to_payment_requests({wallet_id})");
        let wallet = self.get_wallet(&wallet_id).await?;
        // don't hold lock for longer than necessary
        let nostr_event_channel = wallet.read().await.nostr_event_channel();

        tracing::debug!("Subscribing to payment requests from Nostr...");
        let mut nostr_receiver = nostr_event_channel.subscribe();
        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    tracing::info!("subscribe_to_payment_requests cancelled");
                    return Ok(());
                },
                evt = nostr_receiver.recv() => {
                    let received_evt = match evt {
                        Ok(e) => e,
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            tracing::warn!("subscribe_to_payment_requests channel lagged behind");
                            continue;
                        },
                        Err(broadcast::error::RecvError::Closed) => {
                            tracing::warn!("subscribe_to_payment_requests channel closed");
                            return Ok(());
                        },
                    };

                    if let Some(payment_request_id) = wallet.read().await.handle_payment_request_event(received_evt).await {
                        item_callback(payment_request_id);
                    }
                }
            }
        }
    }

    pub async fn wallet_list_payment_requests(
        &self,
        wallet_id: String,
        direction: PaymentRequestDirection,
        states: Vec<PaymentRequestState>,
    ) -> Result<Vec<PaymentRequest>> {
        tracing::debug!("wallet_list_payment_requests({wallet_id})");
        let wallet = self.get_wallet(&wallet_id).await?;
        let res = wallet
            .read()
            .await
            .list_payment_requests(direction, states)
            .await?;
        Ok(res)
    }

    pub async fn wallet_get_payment_request(
        &self,
        wallet_id: String,
        payment_req_id: String,
    ) -> Result<PaymentRequest> {
        tracing::debug!("wallet_get_payment_request({wallet_id}, {payment_req_id})");
        let payment_req_id = Uuid::from_str(&payment_req_id)?;
        let wallet = self.get_wallet(&wallet_id).await?;
        match wallet
            .read()
            .await
            .get_payment_request(payment_req_id)
            .await?
        {
            Some(p) => Ok(p),
            None => Err(Error::PaymentRequestNotFound(payment_req_id)),
        }
    }

    pub async fn wallet_prepare_pay_payment_request(
        &self,
        wallet_id: String,
        payment_req_id: String,
    ) -> Result<PaymentSummary> {
        tracing::debug!("wallet_prepare_pay_payment_request({wallet_id}, {payment_req_id})");
        let payment_req_id = Uuid::from_str(&payment_req_id)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        let tx_id = wallet
            .read()
            .await
            .prepare_pay_payment_request(payment_req_id)
            .await?;
        Ok(tx_id)
    }

    pub async fn wallet_pay_payment_request(&self, wallet_id: String, rid: String) -> Result<Uuid> {
        tracing::debug!("wallet_pay_payment_request({wallet_id}, {rid})");
        let tstamp = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        let p_id = Uuid::from_str(&rid)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        let (tx_id, _) = wallet.read().await.pay(p_id, tstamp).await?;
        Ok(tx_id)
    }

    pub async fn wallet_reject_payment_request(
        &self,
        wallet_id: String,
        payment_req_id: String,
    ) -> Result<()> {
        tracing::debug!("wallet_reject_payment_request({wallet_id}, {payment_req_id})");
        let payment_req_id = Uuid::from_str(&payment_req_id)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        wallet
            .read()
            .await
            .reject_payment_request(payment_req_id)
            .await?;
        Ok(())
    }

    pub async fn wallet_cancel_payment_request(
        &self,
        wallet_id: String,
        payment_req_id: String,
    ) -> Result<()> {
        tracing::debug!("wallet_cancel_payment_request({wallet_id}, {payment_req_id})");
        let payment_req_id = Uuid::from_str(&payment_req_id)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        wallet
            .read()
            .await
            .cancel_payment_request(payment_req_id)
            .await?;
        Ok(())
    }

    pub async fn wallet_estimate_melt(
        &self,
        wallet_id: String,
        amount: u64,
    ) -> Result<MeltEstimation> {
        if amount < Self::MELT_THRESHOLD_SAT {
            return Err(Error::InsufficientOnChainMeltAmount(amount));
        }
        let parsed_amount = bitcoin::Amount::from_sat(amount);
        let wallet = self.get_wallet(&wallet_id).await?;
        let res = wallet.read().await.estimate_melt(parsed_amount).await?;
        Ok(res)
    }

    pub async fn wallet_prepare_melt(
        &self,
        wallet_id: String,
        amount: u64,
        network_fee: u64,
        melt_fee: u64,
        address: String,
        description: Option<String>,
    ) -> Result<PaymentSummary> {
        tracing::debug!(
            "wallet_prepare_melt({wallet_id}, {amount}, {network_fee}, {melt_fee} {address}, {description:?})"
        );

        if amount < Self::MELT_THRESHOLD_SAT {
            return Err(Error::InsufficientOnChainMeltAmount(amount));
        }

        if network_fee == 0 {
            return Err(Error::InsufficientOnChainNetworkFee(network_fee));
        }

        let parsed_amount = bitcoin::Amount::from_sat(amount);
        let parsed_network_fee = bitcoin::Amount::from_sat(network_fee);
        let parsed_melt_fee = bitcoin::Amount::from_sat(melt_fee);
        let parsed_address = bitcoin::Address::from_str(&address)
            .map_err(|_| Error::InvalidBitcoinAddress(address.clone()))?;

        let wallet = self.held_wallet(&wallet_id).await?;
        if !parsed_address.is_valid_for_network(wallet.read().await.network()) {
            return Err(Error::InvalidBitcoinAddress(address.clone()));
        }
        let summary = wallet
            .read()
            .await
            .prepare_melt(
                parsed_amount,
                parsed_network_fee,
                parsed_melt_fee,
                parsed_address,
                description,
            )
            .await?;

        Ok(summary)
    }

    pub async fn wallet_melt(&self, wallet_id: String, rid: String) -> Result<Uuid> {
        let tstamp = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        tracing::debug!("wallet_melt({wallet_id}, {rid}, {tstamp})");

        let wallet = self.held_wallet(&wallet_id).await?;
        let p_id = Uuid::from_str(&rid)?;

        let (tx_id, _) = wallet.read().await.pay(p_id, tstamp).await?;

        Ok(tx_id)
    }

    pub async fn wallet_mint(&self, wallet_id: String, amount: Option<u64>) -> Result<MintSummary> {
        tracing::debug!("wallet_mint({wallet_id}, {amount:?})");

        if let Some(amount) = amount.filter(|amount| *amount < Self::MINT_THRESHOLD_SAT) {
            return Err(Error::InsufficientOnChainMintAmount(amount));
        }

        let parsed_amount = amount.map(bitcoin::Amount::from_sat);
        let wallet = self.held_wallet(&wallet_id).await?;
        let summary = wallet.read().await.mint(parsed_amount).await?;

        Ok(summary)
    }

    pub async fn wallet_reclaim_mint(&self, wallet_id: String, quote_id: String) -> Result<Uuid> {
        tracing::debug!("wallet_reclaim_mint({wallet_id}, {quote_id})");
        let qid = Uuid::from_str(&quote_id)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        let tx_id = wallet.read().await.reclaim_mint(qid).await?;
        Ok(tx_id)
    }

    pub async fn wallet_mint_quotes(
        &self,
        wallet_id: String,
    ) -> Result<Vec<bcr_wallet_core::types::MintQuote>> {
        tracing::debug!("wallet_mint_quotes({wallet_id})");
        let wallet = self.get_wallet(&wallet_id).await?;
        let quotes = wallet.read().await.mint_quotes().await?;
        Ok(quotes)
    }

    pub async fn wallet_mint_quote_status(
        &self,
        wallet_id: String,
        quote_id: String,
    ) -> Result<bcr_common::wire::mint::OnchainMintQuoteStatusResponse> {
        tracing::debug!("wallet_mint_quote_status({wallet_id}, {quote_id})");
        let qid = Uuid::from_str(&quote_id)?;
        let wallet = self.get_wallet(&wallet_id).await?;
        let status = wallet.read().await.mint_quote_status(qid).await?;
        Ok(status)
    }

    pub async fn wallet_mint_config(
        &self,
        wallet_id: String,
    ) -> Result<bcr_common::wire::mint::OnchainMintConfigResponse> {
        tracing::debug!("wallet_mint_config({wallet_id})");
        let wallet = self.get_wallet(&wallet_id).await?;
        let config = wallet.read().await.mint_config().await?;
        Ok(config)
    }

    pub async fn wallet_check_pending_mints(&self, wallet_id: String) -> Result<Vec<Uuid>> {
        tracing::debug!("wallet_check_pending_mints({wallet_id})");
        let wallet = self.held_wallet(&wallet_id).await?;
        let tx_ids = wallet.read().await.check_pending_mints().await?;

        Ok(tx_ids)
    }

    pub async fn wallet_check_pending_commitments(&self, wallet_id: String) -> Result<()> {
        tracing::debug!("wallet_check_pending_commitments({wallet_id})");
        let wallet = self.held_wallet(&wallet_id).await?;
        wallet.read().await.check_pending_commitments().await?;
        Ok(())
    }

    pub async fn wallet_protest_mint(
        &self,
        wallet_id: String,
        quote_id: String,
    ) -> Result<(
        bcr_common::wire::common::ProtestStatus,
        Option<cashu::Amount>,
    )> {
        tracing::debug!("wallet_protest_mint({wallet_id}, {quote_id})");
        let qid = Uuid::from_str(&quote_id)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        let WalletProtestResult { status, result } = wallet.read().await.protest_mint(qid).await?;
        Ok((status, result.map(|(amount, _)| amount)))
    }

    pub async fn wallet_protest_swap(
        &self,
        wallet_id: String,
        commitment_sig: String,
    ) -> Result<(
        bcr_common::wire::common::ProtestStatus,
        Option<cashu::Amount>,
    )> {
        tracing::debug!("wallet_protest_swap({wallet_id}, {commitment_sig})");
        let sig = bitcoin::secp256k1::schnorr::Signature::from_str(&commitment_sig)
            .map_err(|e| Error::SchnorrSignature(e.to_string()))?;
        let wallet = self.held_wallet(&wallet_id).await?;
        let WalletProtestResult { status, result } = wallet.read().await.protest_swap(sig).await?;
        Ok((status, result.map(|(amount, _)| amount)))
    }

    pub async fn wallet_protest_melt(
        &self,
        wallet_id: String,
        quote_id: String,
    ) -> Result<(
        bcr_common::wire::common::ProtestStatus,
        Option<cashu::Amount>,
    )> {
        tracing::debug!("wallet_protest_melt({wallet_id}, {quote_id})");
        let qid = Uuid::from_str(&quote_id)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        let WalletProtestResult { status, result } = wallet.read().await.protest_melt(qid).await?;
        Ok((status, result.map(|(amount, _)| amount)))
    }

    pub async fn wallet_check_pending_melt_commitments(&self, wallet_id: String) -> Result<()> {
        tracing::debug!("wallet_check_pending_melt_commitments({wallet_id})");
        let wallet = self.held_wallet(&wallet_id).await?;
        wallet.read().await.check_pending_melt_commitments().await?;
        Ok(())
    }

    pub async fn wallet_pay(&self, wallet_id: String, rid: String) -> Result<Uuid> {
        let tstamp = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        tracing::debug!("wallet_pay({wallet_id}, {rid}, {tstamp})");

        let wallet = self.held_wallet(&wallet_id).await?;
        let p_id = Uuid::from_str(&rid)?;

        let (tx_id, _) = wallet.read().await.pay(p_id, tstamp).await?;
        Ok(tx_id)
    }

    pub async fn wallet_check_received_payment(
        &self,
        wallet_id: String,
        max_wait_sec: u64,
        p_id: String,
        cancel_token: CancellationToken,
        result_callback: PaymentResultCallback,
    ) -> Result<()> {
        tracing::debug!("wallet_check_received_payment({wallet_id}, {p_id})");

        let p_id = Uuid::from_str(&p_id)?;
        let wallet = self.get_wallet(&wallet_id).await?;

        let max_wait = core::time::Duration::from_secs(max_wait_sec);
        wallet
            .read()
            .await
            .check_received_payment(max_wait, p_id, cancel_token, result_callback)
            .await?;
        Ok(())
    }

    pub async fn wallet_list_tx_ids(&self, wallet_id: String) -> Result<Vec<Uuid>> {
        tracing::debug!("wallet_list_tx_ids({wallet_id})");

        let wallet = self.get_wallet(&wallet_id).await?;
        let tx_ids = wallet.read().await.list_tx_ids().await?;
        Ok(tx_ids)
    }

    pub async fn wallet_list_txs(
        &self,
        wallet_id: String,
        filter: TransactionFilters,
        sort: TransactionSort,
        limit: usize,
        cursor: Option<TransactionCursor>,
    ) -> Result<ListTransactionsResult> {
        tracing::debug!("wallet_list_txs({wallet_id}, {filter:?}, {sort:?}, {limit}, {cursor:?})");

        let wallet = self.get_wallet(&wallet_id).await?;
        let res = wallet
            .read()
            .await
            .list_txs(filter, sort, limit, cursor)
            .await?;
        Ok(res)
    }

    pub async fn wallet_load_tx(&self, wallet_id: String, tx_id: &str) -> Result<Transaction> {
        tracing::debug!("wallet_load_tx({wallet_id}, {tx_id})");

        let tx_id = Uuid::from_str(tx_id)?;
        let wallet = self.get_wallet(&wallet_id).await?;
        let tx = wallet.read().await.load_tx(tx_id).await?;
        Ok(tx)
    }

    pub async fn wallet_edit_tx_memo(
        &self,
        wallet_id: String,
        tx_id: String,
        new_memo: Option<String>,
    ) -> Result<()> {
        tracing::debug!("wallet_edit_tx_memo({wallet_id}, {tx_id}, {new_memo:?})");

        let tx_id = Uuid::from_str(&tx_id)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        wallet.read().await.edit_tx_memo(tx_id, new_memo).await?;
        Ok(())
    }

    pub async fn wallet_reclaim_tx(&self, wallet_id: String, tx_id: &str) -> Result<cashu::Amount> {
        tracing::debug!("wallet_reclaim_tx({wallet_id}, {tx_id})");
        let tx_id = Uuid::from_str(tx_id)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        let amount = wallet.read().await.reclaim_tx(tx_id).await?;
        Ok(amount)
    }

    // Recover pending stale proofs
    pub async fn wallet_recover_pending_stale_proofs(
        &self,
        wallet_id: String,
    ) -> Result<cashu::Amount> {
        tracing::debug!("wallet_recover_pending_stale_proofs({wallet_id})");

        let wallet = self.held_wallet(&wallet_id).await?;
        let wlt = wallet.read().await;

        wlt.recover_pending_stale_proofs_default().await
    }

    // Refund intermint exchanges whose locktime has passed
    pub async fn wallet_refund_expired_exchanges(&self, wallet_id: String) -> Result<usize> {
        tracing::debug!("wallet_refund_expired_exchanges({wallet_id})");
        let wallet = self.held_wallet(&wallet_id).await?;
        let wlt = wallet.read().await;
        let tstamp = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        let refunded = wlt.refund_expired_exchanges(tstamp).await?;

        Ok(refunded)
    }

    // Clean up Spent proofs
    pub async fn wallet_clean_up_spent_proofs(&self, wallet_id: String) -> Result<usize> {
        tracing::debug!("wallet_clean_up_spent_proofs({wallet_id})");
        let wallet = self.held_wallet(&wallet_id).await?;
        let wlt = wallet.read().await;
        let cleaned_up = wlt.clean_up_spent_proofs().await?;
        Ok(cleaned_up)
    }

    pub async fn wallet_reclaim_foreign_mint_proofs(
        &self,
        wallet_id: String,
    ) -> Result<BTreeMap<CurrencyUnit, cashu::Amount>> {
        tracing::debug!("wallet_reclaim_foreign_mint_proofs({wallet_id})");
        let wallet = self.held_wallet(&wallet_id).await?;
        let wlt = wallet.read().await;
        wlt.reclaim_foreign_mint_proofs().await
    }

    // Retry Nostr Messages
    pub async fn wallet_retry_nostr_messages(&self, wallet_id: String) -> Result<usize> {
        tracing::debug!("wallet_retry_nostr_messages({wallet_id})");
        let wallet = self.held_wallet(&wallet_id).await?;
        let wlt = wallet.read().await;
        let retried = wlt.retry_nostr_messages().await?;
        Ok(retried)
    }

    // Reclaims the Nostr event a push notification names in the wallet it was sent to
    pub async fn handle_push(
        &self,
        payload: bcr_wallet_transport::push::PushPayload,
    ) -> Result<SyncReport> {
        tracing::debug!("handle_push({})", payload.event_id);
        let mut handled: Result<SyncReport> =
            Err(Error::WalletNotFound(payload.recipient.to_hex()));
        let mut failed_wallets = Vec::new();
        for wallet_id in self
            .get_purse()
            .wallet_ids_by_npub(&payload.recipient)
            .await?
        {
            let result = match self.held_wallet(&wallet_id).await {
                Ok(wallet) => wallet.read().await.handle_push(payload.event_id).await,
                Err(e) => Err(e),
            };
            if result.is_err() {
                failed_wallets.push(wallet_id);
            }
            handled = match (handled, result) {
                (Ok(report), Ok(more)) => Ok(report.merge(more)),
                (Ok(report), Err(_)) => Ok(report),
                (Err(_), result) => result,
            };
        }
        handled.map(|mut report| {
            report.failed_wallets.extend(failed_wallets);
            report
        })
    }

    pub async fn sync_once(&self, deadline: tokio::time::Instant) -> SyncReport {
        tracing::debug!("sync_once()");
        let sync = |wallet_id: String| async move {
            let mut run = wallet::SyncRun::until(deadline);
            let synced = match self.held_wallet(&wallet_id).await {
                Ok(wallet) => wallet.read().await.sync_once(&mut run).await,
                Err(e) => Err(e),
            };
            let mut report = run.into_report();
            if let Err(e) = synced {
                tracing::warn!("Could not sync wallet {wallet_id}: {e}");
                report.failed_wallets.push(wallet_id);
            }
            report
        };
        let wallet_ids = self.get_purse().ids().await;
        futures::future::join_all(wallet_ids.into_iter().map(sync))
            .await
            .into_iter()
            .fold(SyncReport::default(), SyncReport::merge)
    }

    pub async fn shutdown(self) {
        tracing::debug!("shutdown()");
        for wallet_id in self.get_purse().ids().await {
            if let Some(wallet) = self.get_purse().get_wallet(&wallet_id).await {
                wallet.read().await.shutdown().await;
            }
        }
    }

    // Retries the reclaim of the wallet's Nostr events whose earlier reclaim failed
    pub async fn wallet_retry_push_reclaims(&self, wallet_id: String) -> Result<usize> {
        tracing::debug!("wallet_retry_push_reclaims({wallet_id})");
        let wallet = self.held_wallet(&wallet_id).await?;
        let wlt = wallet.read().await;
        let retried = wlt.retry_push_reclaims().await?;
        Ok(retried)
    }

    // Registers or replaces the wallet's device token at the relay
    pub async fn wallet_register_push_token(
        &self,
        wallet_id: String,
        request: bcr_wallet_transport::push::DeviceRequest,
    ) -> Result<()> {
        tracing::debug!("wallet_register_push_token({wallet_id})");
        let wallet = self.held_wallet(&wallet_id).await?;
        wallet.read().await.register_push_token(request).await
    }

    // Removes the wallet's device token from the relay
    pub async fn wallet_unregister_push_token(
        &self,
        wallet_id: String,
        request: bcr_wallet_transport::push::DeviceRequest,
    ) -> Result<()> {
        tracing::debug!("wallet_unregister_push_token({wallet_id})");
        let wallet = self.held_wallet(&wallet_id).await?;
        wallet.read().await.unregister_push_token(request).await
    }

    // Refreshes the state of all pending transactions of the given wallet
    pub async fn wallet_refresh_txs(&self, wallet_id: String) -> Result<usize> {
        tracing::debug!("wallet_refresh_txs({wallet_id})");
        let wallet = self.held_wallet(&wallet_id).await?;
        let updated = wallet.read().await.refresh_txs().await?;
        Ok(updated)
    }

    // Refreshes the state of the transaction with the given id
    pub async fn wallet_refresh_tx(&self, wallet_id: String, tx_id: &str) -> Result<bool> {
        tracing::debug!("wallet_refresh_tx({wallet_id}, {tx_id})");

        let tx_id = Uuid::from_str(tx_id)?;
        let wallet = self.held_wallet(&wallet_id).await?;
        let updated = wallet.read().await.refresh_tx(tx_id).await?;
        Ok(updated)
    }

    pub fn set_dev_mode(&self, dev_mode: bool) {
        self.cfg.dev_mode.store(dev_mode, Ordering::Relaxed);
    }

    //////////////////////////////////////////////////// Wallet Dev Mode Calls
    pub async fn wallet_dev_mode_detailed_balance(
        &self,
        wallet_id: String,
    ) -> Result<Vec<WalletDetailedBalanceEntry>> {
        tracing::debug!("dev_mode_detailed_wallet_balance({wallet_id})");
        if !self.cfg.dev_mode.load(Ordering::Relaxed) {
            return Err(Error::NoDevMode);
        }

        let wallet = self.get_wallet(&wallet_id).await?;
        wallet.read().await.dev_mode_detailed_balance().await
    }

    //////////////////////////////////////////////////// General App-Level calls
    /// Runs the regular jobs for each interval
    /// This should be called in an interval and on app initialization
    pub async fn run_jobs(&self) -> Result<()> {
        tracing::info!("Run Jobs triggered");
        if self.execute_regular_jobs().await {
            tracing::info!("Run Regular Jobs executed successfully");
        } else {
            tracing::info!(
                "Run Regular Jobs executed with some errors - will run again at the next interval."
            );
        }

        Ok(())
    }

    pub async fn check_btc_tx_status(
        &self,
        tx_id: String,
        bitcoin_network: String,
    ) -> Result<BtcTxStatus> {
        tracing::debug!("check_btc_tx_status({tx_id}, {bitcoin_network})");
        let parsed_network = bitcoin::Network::from_str(&bitcoin_network)
            .map_err(|_| Error::InvalidBitcoinNetwork(bitcoin_network))?;
        let parsed_tx_id =
            bitcoin::Txid::from_str(&tx_id).map_err(|_| Error::InvalidBitcoinTxId(tx_id))?;
        let res = self
            .btc_cl
            .check_status_for_transaction(parsed_tx_id, parsed_network)
            .await?;
        Ok(res)
    }

    pub async fn execute_regular_jobs(&self) -> bool {
        let mut job_failed = false;

        let wallet_ids = self.get_purse().ids().await;
        for wallet_id in wallet_ids.iter() {
            match self.wallet_refresh_txs(wallet_id.to_owned()).await {
                Ok(updated) => {
                    tracing::info!("Updated {updated} transactions for wallet {wallet_id}");
                }
                Err(e) => {
                    job_failed = true;
                    tracing::error!(
                        "Error running wallet_refresh_txs job for wallet {wallet_id}: {e}"
                    );
                }
            };
            match self.wallet_check_pending_mints(wallet_id.to_owned()).await {
                Ok(result) => {
                    tracing::info!(
                        "Received {} transactions from pending mints for wallet {wallet_id}, Tx Ids: {:?}",
                        result.len(),
                        result
                            .iter()
                            .map(|txid| txid.to_string())
                            .collect::<Vec<String>>()
                    );
                }
                Err(e) => {
                    job_failed = true;
                    tracing::error!(
                        "Error running wallet_check_pending_mints job for wallet {wallet_id}: {e}"
                    );
                }
            }
            match self
                .wallet_check_pending_commitments(wallet_id.to_owned())
                .await
            {
                Ok(()) => {
                    tracing::info!("Checked pending commitments for wallet {wallet_id}");
                }
                Err(e) => {
                    job_failed = true;
                    tracing::error!(
                        "Error running wallet_check_pending_commitments job for wallet {wallet_id}: {e}"
                    );
                }
            }
            let recovered = async {
                let wallet = self.held_wallet(wallet_id).await?;
                let wlt = wallet.read().await;
                wlt.recover_pending_stale_proofs().await
            }
            .await;
            match recovered {
                Ok(recovered) => {
                    tracing::info!(
                        "Recovered pending stale proofs for wallet {wallet_id}: {recovered:?}"
                    );
                }
                Err(e) => {
                    job_failed = true;
                    tracing::error!(
                        "Error running wallet_recover_pending_stale_proofs job for wallet {wallet_id}: {e}"
                    );
                }
            }
            match self
                .wallet_refund_expired_exchanges(wallet_id.to_owned())
                .await
            {
                Ok(refunded) => {
                    tracing::info!(
                        "Refunded expired exchanges for wallet {wallet_id}, refunded: {refunded}"
                    );
                }
                Err(e) => {
                    job_failed = true;
                    tracing::error!(
                        "Error running wallet_refund_expired_exchanges job for wallet {wallet_id}: {e}"
                    );
                }
            }
            match self
                .wallet_check_pending_melt_commitments(wallet_id.to_owned())
                .await
            {
                Ok(()) => {
                    tracing::info!("Checked pending melt commitments for wallet {wallet_id}");
                }
                Err(e) => {
                    job_failed = true;
                    tracing::error!(
                        "Error running wallet_check_pending_melt_commitments job for wallet {wallet_id}: {e}"
                    );
                }
            }
            match self
                .wallet_clean_up_spent_proofs(wallet_id.to_owned())
                .await
            {
                Ok(num) => {
                    tracing::info!("Cleaned up {num} spent proofs for wallet {wallet_id}");
                }
                Err(e) => {
                    job_failed = true;
                    tracing::error!(
                        "Error running wallet_clean_up_spent_proofs job for wallet {wallet_id}: {e}"
                    );
                }
            }
            match self
                .wallet_reclaim_foreign_mint_proofs(wallet_id.to_owned())
                .await
            {
                Ok(reclaimed) => {
                    for (unit, sum) in reclaimed {
                        tracing::info!(
                            "Reclaimed {sum} {unit} from foreign mint proofs for wallet {wallet_id}"
                        );
                    }
                }
                Err(e) => {
                    job_failed = true;
                    tracing::error!(
                        "Error running wallet_reclaim_foreign_mint_proofs job for wallet {wallet_id}: {e}"
                    );
                }
            }
            match self.wallet_retry_nostr_messages(wallet_id.to_owned()).await {
                Ok(retried) => {
                    tracing::info!("Retried {retried} nostr messages for wallet {wallet_id}");
                }
                Err(e) => {
                    job_failed = true;
                    tracing::error!(
                        "Error running wallet_refresh_txs job for wallet {wallet_id}: {e}"
                    );
                }
            };
            match self.wallet_retry_push_reclaims(wallet_id.to_owned()).await {
                Ok(retried) => {
                    tracing::info!("Retried {retried} push reclaims for wallet {wallet_id}");
                }
                Err(e) => {
                    job_failed = true;
                    tracing::error!(
                        "Error running wallet_retry_push_reclaims job for wallet {wallet_id}: {e}"
                    );
                }
            };
        }

        if let Err(e) = self.purse_migrate_rabid().await {
            job_failed = true;
            tracing::error!("Error running purse_migrate_rabid job: {e}");
        }

        // successful = true
        !job_failed
    }
}

pub fn init_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

pub fn generate_random_mnemonic(network: bitcoin::Network) -> (String, String) {
    tracing::info!("Generate random 12-word mnemonic");
    let returned =
        bip39::Mnemonic::generate_in(bip39::Language::English, bip39::WordCount::Words12);
    match returned {
        Ok(mnemonic) => {
            let seed = seed_from_mnemonic(&mnemonic);
            (mnemonic.to_string(), build_wallet_id(&seed, network))
        }
        Err(e) => {
            tracing::error!("generate_random_mnemonic(): {e}");
            (String::default(), String::default())
        }
    }
}

pub fn get_wallet_id(mnemonic: &bip39::Mnemonic, network: bitcoin::Network) -> String {
    let seed = seed_from_mnemonic(mnemonic);
    build_wallet_id(&seed, network)
}

pub const MAX_TOKEN_SIZE_BYTES: usize = 128 * 1024;

pub fn is_valid_token(token: &str) -> Result<Token> {
    if token.len() > MAX_TOKEN_SIZE_BYTES {
        return Err(Error::TokenTooLarge(token.len(), MAX_TOKEN_SIZE_BYTES));
    }
    let token = Token::from_str(token).map_err(|e| Error::InvalidToken(e.to_string()))?;
    token.value()?;
    Ok(token)
}

// FFI types

#[derive(Default, Clone, Debug)]
pub struct WalletCurrencyUnit {
    pub unit: String,
}

#[derive(Clone, Debug)]
pub struct CreatedToken {
    pub tx_id: Uuid,
    pub token: Token,
}

async fn create_new_wallet(
    cfg: CreateWalletConfig,
    db_version: u32,
    swap_expiry: time::Duration,
    mint_timeouts: MintTimeouts,
    db: Arc<Database>,
    contact_repo: Arc<dyn ContactStoreApi>,
    events: EventBus,
) -> Result<Arc<RwLock<wallet::Wallet>>> {
    let seed = seed_from_mnemonic(&cfg.mnemonic);
    let keypair = keypair_from_mnemonic(&cfg.mnemonic);
    let client = HttpClientExt::new(cfg.default_mint_url.clone(), mint_timeouts);

    let wallet_id = build_wallet_id(&seed, cfg.network);
    let clowder_id = client.get_clowder_id().await?;
    let keyset_infos: HashMap<ecash::Id, ecash::KeySetInfo> = client
        .get_mint_keysets()
        .await?
        .into_iter()
        .map(|k| (k.id, k))
        .collect();
    let betas = client
        .get_clowder_betas()
        .await?
        .into_iter()
        .filter(|b| b.clowder_id != clowder_id)
        .map(Into::into)
        .collect();
    let unit = cfg.default_unit.unwrap_or(CurrencyUnit::Sat);
    let offered = wallet::pockets::offered_units(&keyset_infos);
    if !offered.contains(&unit) {
        return Err(Error::DefaultUnitNotInMint(offered.into_iter().collect()));
    }

    let nostr_cl = Arc::new(nostr::Client::new(&keypair, cfg.nostr_relays.clone()).await?);

    let w_cfg = WalletConfig {
        wallet_id,
        name: cfg.name,
        network: cfg.network,
        mint: cfg.default_mint_url,
        mint_keyset_infos: keyset_infos,
        clowder_id,
        unit,
        pub_key: keypair.public_key(),
        betas,
        nostr_relays: cfg.nostr_relays,
    };
    build_wallet(
        w_cfg,
        client,
        db_version,
        swap_expiry,
        mint_timeouts,
        db,
        contact_repo,
        seed,
        nostr_cl,
        events,
    )
    .await
}

async fn build_wallet(
    w_cfg: WalletConfig,
    client: HttpClientExt,
    db_version: u32,
    swap_expiry: time::Duration,
    mint_timeouts: MintTimeouts,
    db: Arc<Database>,
    contactdb: Arc<dyn ContactStoreApi>,
    seed: Seed,
    nostr_cl: Arc<nostr::Client>,
    events: EventBus,
) -> Result<Arc<RwLock<wallet::Wallet>>> {
    // building wallet dbs
    let (tx_repo, nostrdb, pending_incoming_payment_request_db) =
        build_wallet_dbs(db_version, &w_cfg.wallet_id, &w_cfg.unit, db.clone(), seed).await?;

    let nostr_repo = Arc::new(nostrdb);
    let nostr_event_channel = NostrEventChannel::new();
    let nostr_consumer = nostr::Consumer::new(
        nostr_cl.clone(),
        nostr_repo.clone(),
        nostr_event_channel.clone(),
    );
    let nostr_transport = nostr::Transport::new(nostr_cl, nostr_repo.clone());

    // building the pocket
    let betas: Vec<(types::WalletBeta, Arc<dyn ClowderMintConnector>)> = w_cfg
        .betas
        .into_iter()
        .map(|beta| {
            let client = Arc::new(HttpClientExt::new(beta.url.clone(), mint_timeouts));
            (beta, client as Arc<dyn ClowderMintConnector>)
        })
        .collect();

    let beta_provider = Arc::new(pocket::RandomBetaProvider::new(
        betas.iter().map(|(_, client)| client.clone()).collect(),
        w_cfg.clowder_id,
    )?);

    // build pockets
    let pocket_factory: Arc<wallet::pockets::PocketFactory> = {
        let wallet_id = w_cfg.wallet_id.clone();

        Arc::new(move |unit, beta| {
            let (pocketdb, mintmeltdb) = build_pocket_dbs(&wallet_id, unit, db.clone(), seed)?;

            let pocketdb = Arc::new(pocketdb);
            let pocket = Box::new(pocket::unit::Pocket::new(
                unit.clone(),
                pocketdb.clone(),
                Arc::new(mintmeltdb),
                seed,
                beta,
            ));

            Ok(wallet::pockets::PocketSlot {
                pocket,
                journal: pocketdb,
            })
        })
    };

    let slots = wallet::pockets::held_units(&w_cfg.unit, &w_cfg.mint_keyset_infos)
        .into_iter()
        .map(|unit| {
            let slot = pocket_factory(&unit, beta_provider.clone())?;
            Ok((unit, slot))
        })
        .collect::<Result<wallet::pockets::PocketSlots>>()?;
    let pockets = wallet::pockets::Pockets::new(w_cfg.unit, slots);

    // Wrap the client with SentinelClient to send events to sentinel nodes
    let client = {
        let cl = external::mint::SentinelClient::new(client);
        Arc::new(cl) as Arc<dyn ClowderMintConnector>
    };

    let new_wallet = wallet::Wallet::new(
        w_cfg.network,
        client,
        w_cfg.mint_keyset_infos,
        Arc::new(tx_repo),
        contactdb,
        Arc::new(pending_incoming_payment_request_db),
        pockets,
        pocket_factory,
        w_cfg.name,
        w_cfg.wallet_id,
        w_cfg.pub_key,
        w_cfg.clowder_id,
        betas,
        Arc::new(move |url| Arc::new(external::mint::HttpClientExt::new(url, mint_timeouts))),
        swap_expiry,
        Arc::new(nostr_transport),
        nostr_event_channel,
        nostr_repo,
        Arc::new(nostr_consumer),
        events,
    )
    .await;

    Ok(new_wallet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet::tests::RealProofs;
    use bcr_common::wire::clowder as wire_clowder;
    use bcr_wallet_persistence::PurseRepository;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    pub(crate) fn app_state_of(purse: Arc<purse::Purse<wallet::Wallet>>) -> Arc<AppState> {
        let db_path = std::env::temp_dir().join(format!("wallet-core-{}.redb", Uuid::new_v4()));
        let db = create_db(&db_path).expect("can create the database");
        std::fs::remove_file(&db_path).expect("can unlink the open database");
        Arc::new(AppState {
            purse,
            db: Arc::new(db),
            cfg: AppStateConfig {
                db_path,
                mnemonics: HashMap::new(),
                swap_expiry: time::Duration::seconds(60),
                esplora_base_urls: vec![],
                mint_timeouts: Default::default(),
                dev_mode: AtomicBool::new(false),
            },
            btc_cl: Arc::new(external::bitcoin::BitcoinClient::new(vec![])),
        })
    }

    async fn mint_offering(units: &[CurrencyUnit]) -> mockito::ServerGuard {
        let keysets: Vec<_> = units
            .iter()
            .enumerate()
            .map(|(i, unit)| wallet::tests::test_keyset(unit.clone(), [i as u8; 32], None).0)
            .collect();
        let node_id = bcr_wallet_persistence::test_utils::tests::test_pub_key();
        let betas = wire_clowder::ConnectedMintsResponse {
            mints: vec![wire_clowder::ConnectedMintResponse {
                mint: "https://beta.example".parse().unwrap(),
                clowder: "https://clowder.example".parse().unwrap(),
                node_id: bcr_wallet_persistence::test_utils::tests::test_other_pub_key(),
            }],
        };
        let info = wire_clowder::ClowderNodeInfo {
            change_address: "tb1qteyk7pfvvql2r2zrsu4h4xpvju0nz7ykvguyk0"
                .parse()
                .unwrap(),
            eiou_address: None,
            multisig_agg_xonly: node_id.x_only_public_key().0,
            node_id,
            uptime_timestamp: 0,
            version: String::new(),
            network: bitcoin::Network::Testnet,
        };
        let mut server = mockito::Server::new_async().await;
        for (path, body) in [
            (
                "/keysets",
                serde_json::json!({ "keysets": keysets }).to_string(),
            ),
            ("/betas", serde_json::to_string(&betas).unwrap()),
            ("/info", serde_json::to_string(&info).unwrap()),
        ] {
            server
                .mock("GET", mockito::Matcher::Regex(format!("{path}($|\\?)")))
                .with_header("content-type", "application/json")
                .with_body(body)
                .create_async()
                .await;
        }
        server
    }

    async fn create_wallet_at(
        server: &mockito::ServerGuard,
        default_unit: Option<CurrencyUnit>,
    ) -> Result<Arc<RwLock<wallet::Wallet>>> {
        let db_path = std::env::temp_dir().join(format!("wallet-core-{}.redb", Uuid::new_v4()));
        let db = create_db(&db_path).expect("can create the database");
        std::fs::remove_file(&db_path).expect("can unlink the open database");
        let network = bitcoin::Network::Testnet;
        let cfg = CreateWalletConfig {
            name: "wallet".to_owned(),
            network,
            nostr_relays: vec![],
            mnemonic: generate_random_mnemonic(network).0.parse().unwrap(),
            default_mint_url: server.url().parse().unwrap(),
            default_unit,
        };
        create_new_wallet(
            cfg,
            AppState::DB_VERSION,
            time::Duration::seconds(60),
            Default::default(),
            Arc::new(db),
            Arc::new(bcr_wallet_persistence::MockContactStoreApi::new()),
            EventBus::default(),
        )
        .await
    }

    #[tokio::test]
    async fn a_new_wallet_holds_every_unit_of_its_mint() {
        let server = mint_offering(&[CurrencyUnit::Sat, CurrencyUnit::Eur]).await;
        for (asked, default) in [
            (None, CurrencyUnit::Sat),
            (Some(CurrencyUnit::Eur), CurrencyUnit::Eur),
        ] {
            let wallet = create_wallet_at(&server, asked).await.unwrap();
            let balances = wallet.read().await.balance().await.unwrap();
            assert_eq!(balances.default_unit(), &default);
            assert!(
                balances
                    .by_unit()
                    .keys()
                    .eq([&CurrencyUnit::Sat, &CurrencyUnit::Eur])
            );
        }
    }

    #[tokio::test]
    async fn a_new_wallet_needs_its_default_unit_at_the_mint() {
        let server = mint_offering(&[CurrencyUnit::Eur]).await;
        for asked in [None, Some(CurrencyUnit::Usd)] {
            let err = create_wallet_at(&server, asked).await.err().unwrap();
            assert!(
                matches!(err, Error::DefaultUnitNotInMint(units) if units == [CurrencyUnit::Eur])
            );
        }
    }

    #[tokio::test]
    async fn open_stops_waiting_for_a_stalled_mint_at_the_deadline() {
        let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mint = url::Url::parse(&format!("http://{}", stalled.local_addr().unwrap())).unwrap();
        let stored = WalletConfig {
            mint: mint.clone(),
            betas: vec![types::WalletBeta {
                url: mint,
                clowder_id: None,
            }],
            ..purse::tests::wlt_cfg()
        };
        let db_path = std::env::temp_dir().join(format!("wallet-core-{}.redb", Uuid::new_v4()));
        {
            let db = Arc::new(create_db(&db_path).unwrap());
            let (pursedb, _) = build_pursedbs(AppState::DB_VERSION, db).await.unwrap();
            pursedb.store(stored.clone()).await.unwrap();
        }
        let (mnemonic, _) = generate_random_mnemonic(stored.network);
        let cfg = AppStateConfig {
            db_path: db_path.clone(),
            mnemonics: HashMap::from([(stored.wallet_id.clone(), mnemonic.parse().unwrap())]),
            swap_expiry: time::Duration::seconds(60),
            esplora_base_urls: vec![],
            mint_timeouts: Default::default(),
            dev_mode: AtomicBool::new(false),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);

        let app = tokio::time::timeout(Duration::from_secs(5), AppState::open(cfg, Some(deadline)))
            .await
            .expect("open returns at the deadline")
            .unwrap();

        assert_eq!(app.get_purse().ids().await, vec![stored.wallet_id]);
        app.shutdown().await;
        std::fs::remove_file(db_path).unwrap();
    }

    #[tokio::test]
    async fn wallet_balance_stays_the_pre_migration_total_through_the_exchange_and_the_swap() {
        let f = RealProofs::new().await;
        let app = app_state_of(f.purse.clone());
        let total = |app: Arc<AppState>| async move {
            tokio::time::timeout(Duration::from_secs(5), app.wallet_balance("w-1".to_owned()))
                .await
                .expect("the balance does not wait for the migration")
                .unwrap()
                .default_balance()
                .total
        };
        assert_eq!(total(app.clone()).await, cashu::Amount::from(100));
        let exchange = f.pause_after_proofs_are_journaled();
        let swap = f.pause_before_proofs_are_marked_swapped();
        let migrating = app.clone();
        let migration = tokio::spawn(async move { migrating.purse_migrate_rabid().await });

        exchange.entered.await.unwrap();
        assert_eq!(total(app.clone()).await, cashu::Amount::from(100));
        exchange.release.send(()).unwrap();

        swap.entered.await.unwrap();
        assert_eq!(total(app.clone()).await, cashu::Amount::from(100));
        swap.release.send(()).unwrap();

        migration.await.unwrap().unwrap();
        assert_eq!(total(app).await, cashu::Amount::from(100));
    }
}
