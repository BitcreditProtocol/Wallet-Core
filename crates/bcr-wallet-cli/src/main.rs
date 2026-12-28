use std::{collections::HashMap, path::PathBuf, str::FromStr, time::Duration};

use anyhow::Result;
use bcr_common::cashu::CurrencyUnit;
use bcr_wallet_api::{
    AppState, MintTimeouts, config::AppStateConfig, generate_random_mnemonic, get_wallet_id,
    is_valid_token,
};
use clap::{Parser, Subcommand};
use nostr::types::RelayUrl;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::info;
use tracing_subscriber::{
    filter::{FilterFn, LevelFilter},
    prelude::*,
};

mod command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliSettings {
    pub log_level: String,
    pub db_path: PathBuf,
    pub esplora_base_urls: Vec<url::Url>,
    /// How long a committed swap asks the mint to hold its inputs
    #[serde(default = "default_swap_expiry_minutes")]
    pub swap_expiry_minutes: u32,
    #[serde(default = "default_mint_connect_timeout_secs")]
    pub mint_connect_timeout_secs: u64,
    #[serde(default = "default_mint_request_timeout_secs")]
    pub mint_request_timeout_secs: u64,
    pub wallets: HashMap<String, WalletSettings>,
}

fn default_swap_expiry_minutes() -> u32 {
    15
}

fn default_mint_connect_timeout_secs() -> u64 {
    MintTimeouts::default().connect.as_secs()
}

fn default_mint_request_timeout_secs() -> u64 {
    MintTimeouts::default().request.as_secs()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalletSettings {
    pub mint_url: url::Url,
    pub mnemonic: bip39::Mnemonic,
    pub network: bitcoin::Network,
    pub nostr_relays: Vec<RelayUrl>,
}

#[derive(Parser)]
#[command(name = "cli-wallet")]
#[command(about = "A simple command line wallet")]
struct Cli {
    #[arg(short, long, default_value = "default")]
    wallet: String,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    #[command(name = "info")]
    Info,
    #[command(name = "status")]
    Status,
    #[command(name = "wait")]
    Wait,
    #[command(name = "events")]
    Events {
        #[arg(long, default_value_t = 60)]
        seconds: u64,
    },
    #[command(name = "add_wallet")]
    AddWallet {
        id: String,
        /// The currency unit of calls that name none, sat if not given
        #[arg(long)]
        default_unit: Option<CurrencyUnit>,
    },
    #[command(name = "delete_wallet")]
    DeleteWallet { id: String },
    #[command(name = "restore_wallet")]
    RestoreWallet {
        id: String,
        /// The currency unit of calls that name none, sat if not given
        #[arg(long)]
        default_unit: Option<CurrencyUnit>,
    },
    #[command(name = "rename_wallet")]
    RenameWallet { id: String, new_name: String },
    #[command(name = "receive")]
    Receive { id: String, token: String },
    #[command(name = "send_payment")]
    SendPayment { id: String, input: String },
    #[command(name = "pay_by_token")]
    PayByToken {
        id: String,
        amount: u64,
        description: Option<String>,
    },
    #[command(name = "pay_to_contact")]
    PayToContact {
        id: String,
        contact_id: String,
        amount: u64,
        description: Option<String>,
    },
    #[command(name = "pay_to_node_id")]
    PayToNodeId {
        id: String,
        node_id: String,
        amount: u64,
        description: Option<String>,
    },
    #[command(name = "reclaim")]
    Reclaim { id: String, tx_id: String },
    #[command(name = "recover_stale")]
    RecoverStale { id: String },
    #[command(name = "melt")]
    Melt {
        id: String,
        amount: u64,
        address: String,
        description: Option<String>,
    },
    #[command(name = "mint")]
    Mint { id: String, amount: Option<u64> },
    #[command(name = "reclaim_mint")]
    ReclaimMint { id: String, quote_id: String },
    #[command(name = "mint_quotes")]
    MintQuotes { id: String },
    #[command(name = "mint_status")]
    MintStatus { id: String, quote_id: String },
    #[command(name = "mint_config")]
    MintConfig { id: String },
    #[command(name = "protest_mint")]
    ProtestMint { id: String, quote_id: String },
    #[command(name = "protest_swap")]
    ProtestSwap { id: String, commitment_sig: String },
    #[command(name = "protest_melt")]
    ProtestMelt { id: String, quote_id: String },
    #[command(name = "migrate_rabid")]
    MigrateRabid,
    #[command(name = "run_jobs")]
    RunJobs,
    #[command(name = "gen_mnemonic")]
    GenMnemonic { network: bitcoin::Network },
    #[command(name = "check_btc_tx")]
    CheckBtcTx {
        tx_id: bitcoin::Txid,
        network: bitcoin::Network,
    },
    #[command(name = "wallet_id")]
    WalletId {
        network: bitcoin::Network,
        #[arg(num_args = 12..=24)]
        mnemonic: Vec<String>,
    },
    #[command(name = "check_token")]
    CheckToken { token: String },
    #[command(name = "check_rabid_offline")]
    CheckRabidOffline { id: String },
    #[command(name = "edit_tx_memo")]
    EditTxMemo {
        id: String,
        tx_id: String,
        new_memo: Option<String>,
    },
    #[command(name = "add_contact")]
    AddContact {
        network: bitcoin::Network,
        name: String,
        node_id: String,
    },
    #[command(name = "edit_contact")]
    EditContact {
        network: bitcoin::Network,
        contact_id: String,
        node_id: String,
        email: String,
        name: String,
        company: String,
    },
    #[command(name = "delete_contact")]
    DeleteContact {
        network: bitcoin::Network,
        contact_id: String,
    },
    #[command(name = "get_contact")]
    GetContact {
        network: bitcoin::Network,
        contact_id: String,
    },
    #[command(name = "list_contacts")]
    ListContacts {
        network: bitcoin::Network,
        search_term: Option<String>,
    },
    #[command(name = "create_shareable_payment_req")]
    CreateShareablePaymentRequest { id: String, amount: u64 },
    #[command(name = "pay_shared_payment_req")]
    PaySharedPaymentRequest { id: String, payment_req: String },
    #[command(name = "req_payment_from_contact")]
    RequestPaymentFromContact {
        id: String,
        contact_id: String,
        amount: u64,
    },
    #[command(name = "req_payment_from_node_id")]
    RequestPaymentFromNodeId {
        id: String,
        node_id: String,
        amount: u64,
    },
    #[command(name = "subscribe_to_prs")]
    SubscribeToPaymentRequests { id: String },
    #[command(name = "list_prs")]
    ListPaymentRequests { id: String },
    #[command(name = "get_pr")]
    GetPaymentRequest { id: String, payment_req_id: String },
    #[command(name = "pay_pr")]
    PayPaymentRequest { id: String, payment_req_id: String },
    #[command(name = "reject_pr")]
    RejectPaymentRequest { id: String, payment_req_id: String },
    #[command(name = "cancel_pr")]
    CancelPaymentRequest { id: String, payment_req_id: String },
}

fn text(text: String) -> (String, String) {
    (text.clone(), text)
}

fn emit<T: Serialize>(json: bool, label: &str, (text, value): (String, T)) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(&value)?);
    } else {
        info!("{label}: {text}");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let settings_file =
        std::env::var("SETTINGS_FILE").unwrap_or_else(|_| format!("{}.toml", cli.wallet));
    let settings = config::Config::builder()
        .add_source(config::File::with_name(&settings_file))
        .add_source(config::Environment::with_prefix("WLLT"))
        .build()?;

    let settings: CliSettings = settings.try_deserialize()?;

    tracing_log::LogTracer::init().expect("LogTracer init");
    let level_filter = LevelFilter::from_str(&settings.log_level)?;
    let stdout_log = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(level_filter)
        .with_filter(FilterFn::new(|md| {
            md.target().starts_with("bcr_wallet_cli")
                || md.target().starts_with("bcr_wallet_core")
                || md.target().starts_with("bcr_wallet_persistence")
                || md.target().starts_with("bcr_wallet_transport")
                || md.target().starts_with("bcr_wallet_api")
        }));
    let subscriber = tracing_subscriber::registry().with(stdout_log);
    tracing::subscriber::set_global_default(subscriber)
        .expect("tracing::subscriber::set_global_default");

    eprintln!("{LOGO}");

    let app_state_cfg = AppStateConfig {
        db_path: settings.db_path.clone(),
        mnemonics: settings
            .wallets
            .iter()
            .map(|(wid, w)| (wid.to_owned(), w.mnemonic.to_owned()))
            .collect(),
        swap_expiry: time::Duration::minutes(settings.swap_expiry_minutes.into()),
        esplora_base_urls: settings.esplora_base_urls,
        dev_mode: false.into(),
        mint_timeouts: MintTimeouts {
            connect: Duration::from_secs(settings.mint_connect_timeout_secs),
            request: Duration::from_secs(settings.mint_request_timeout_secs),
        },
    };
    let app_state = AppState::initialize(app_state_cfg).await?;

    match cli.command {
        Commands::Info => {
            emit(
                cli.json,
                &format!("Info for {}", cli.wallet),
                command::cmd_info(&app_state).await?,
            )?;
        }
        Commands::Status => {
            emit(
                cli.json,
                &format!("Status for {}", cli.wallet),
                command::cmd_status(&app_state).await?,
            )?;
        }
        Commands::Wait => {
            emit(
                cli.json,
                &format!("Wait for {}", cli.wallet),
                text("120 seconds".into()),
            )?;
            tokio::time::sleep(std::time::Duration::from_secs(120)).await;
        }
        Commands::Events { seconds } => {
            emit(
                cli.json,
                &format!("Wallet events for {}", cli.wallet),
                text(command::cmd_events(&app_state, seconds).await?),
            )?;
        }
        Commands::Receive { id, token } => {
            emit(
                cli.json,
                &format!("Receiving for {}", cli.wallet),
                command::cmd_receive(&app_state, &cli.wallet, &token, &id).await?,
            )?;
        }
        Commands::AddWallet { id, default_unit } => {
            emit(
                cli.json,
                &format!("Adding wallet for {}", cli.wallet),
                command::cmd_add_wallet(
                    &app_state,
                    &cli.wallet,
                    &settings.wallets[&id],
                    default_unit,
                )
                .await?,
            )?;
        }
        Commands::DeleteWallet { id } => {
            emit(
                cli.json,
                &format!("Deleting wallet for {}", cli.wallet),
                text(command::cmd_delete_wallet(&app_state, &cli.wallet, &id).await?),
            )?;
        }
        Commands::RenameWallet { id, new_name } => {
            emit(
                cli.json,
                &format!("Renaming wallet for {}", cli.wallet),
                text(command::cmd_rename_wallet(&app_state, &cli.wallet, &id, &new_name).await?),
            )?;
        }
        Commands::RestoreWallet { id, default_unit } => {
            emit(
                cli.json,
                &format!("Restoring wallet for {}", cli.wallet),
                command::cmd_restore_wallet(
                    &app_state,
                    &cli.wallet,
                    &settings.wallets[&id],
                    default_unit,
                )
                .await?,
            )?;
        }
        Commands::SendPayment { id, input } => {
            emit(
                cli.json,
                &format!("Sending Payment for {}, Input: {input}", cli.wallet),
                text(command::cmd_send_payment(&app_state, &cli.wallet, &input, &id).await?),
            )?;
        }
        Commands::PayByToken {
            id,
            amount,
            description,
        } => {
            emit(
                cli.json,
                &format!(
                    "Payment by Token for {}, Amount: {amount}, Description: {description:?}",
                    cli.wallet
                ),
                command::cmd_pay_by_token(
                    &app_state,
                    &cli.wallet,
                    &id,
                    amount,
                    description.clone(),
                )
                .await?,
            )?;
        }
        Commands::PayToContact {
            id,
            contact_id,
            amount,
            description,
        } => {
            emit(
                cli.json,
                &format!(
                    "Payment to Contact {contact_id} for {}, Amount: {amount}, Description: {description:?}",
                    cli.wallet
                ),
                text(
                    command::cmd_pay_to_contact(
                        &app_state,
                        &cli.wallet,
                        &id,
                        &contact_id,
                        amount,
                        description.clone(),
                    )
                    .await?,
                ),
            )?;
        }
        Commands::PayToNodeId {
            id,
            node_id,
            amount,
            description,
        } => {
            emit(
                cli.json,
                &format!(
                    "Payment to Node ID {node_id} for {}, Amount: {amount}, Description: {description:?}",
                    cli.wallet
                ),
                text(
                    command::cmd_pay_to_node_id(
                        &app_state,
                        &cli.wallet,
                        &id,
                        &node_id,
                        amount,
                        description.clone(),
                    )
                    .await?,
                ),
            )?;
        }
        Commands::GenMnemonic { network } => {
            let (mnemonic, wallet_id) = generate_random_mnemonic(network);
            emit(
                cli.json,
                "Generated",
                (
                    format!("Wallet ID: {wallet_id}\nMnemonic: {mnemonic}"),
                    json!({"wallet_id": wallet_id, "mnemonic": mnemonic}),
                ),
            )?;
        }
        Commands::CheckBtcTx { tx_id, network } => {
            emit(
                cli.json,
                &format!("CheckBTCtx for {}", cli.wallet),
                text(command::cmd_check_btc_tx(&app_state, &cli.wallet, &tx_id, network).await?),
            )?;
        }
        Commands::WalletId { network, mnemonic } => {
            let mnemonic = mnemonic.join(" ");
            let mnemonic = bip39::Mnemonic::from_str(&mnemonic).expect("is a valid mnemonic");
            let wallet_id = get_wallet_id(&mnemonic, network);
            emit(
                cli.json,
                "Wallet ID",
                (wallet_id.clone(), json!({"wallet_id": wallet_id})),
            )?;
        }
        Commands::Reclaim { id, tx_id } => {
            emit(
                cli.json,
                &format!("Reclaim for {}", cli.wallet),
                text(command::cmd_reclaim(&app_state, &cli.wallet, &id, &tx_id).await?),
            )?;
        }
        Commands::RecoverStale { id } => {
            emit(
                cli.json,
                &format!("Recover Stale proofs for {}", cli.wallet),
                text(command::cmd_recover_stale(&app_state, &cli.wallet, &id).await?),
            )?;
        }
        Commands::Melt {
            id,
            amount,
            address,
            description,
        } => {
            emit(
                cli.json,
                &format!("Melt for {}", cli.wallet),
                command::cmd_melt(&app_state, &cli.wallet, &id, amount, &address, &description)
                    .await?,
            )?;
        }
        Commands::Mint { id, amount } => {
            emit(
                cli.json,
                &format!("Mint for {}", cli.wallet),
                command::cmd_mint(&app_state, &cli.wallet, &id, amount).await?,
            )?;
        }
        Commands::ReclaimMint { id, quote_id } => {
            emit(
                cli.json,
                &format!("Reclaim Mint for {}", cli.wallet),
                text(command::cmd_reclaim_mint(&app_state, &cli.wallet, &id, &quote_id).await?),
            )?;
        }
        Commands::MintQuotes { id } => {
            let quotes = app_state.wallet_mint_quotes(id).await?;
            emit(cli.json, "Mint quotes", (format!("{quotes:?}"), quotes))?;
        }
        Commands::MintStatus { id, quote_id } => {
            let status = app_state.wallet_mint_quote_status(id, quote_id).await?;
            emit(cli.json, "Mint status", (format!("{status:?}"), status))?;
        }
        Commands::MintConfig { id } => {
            let config = app_state.wallet_mint_config(id).await?;
            emit(cli.json, "Mint config", (format!("{config:?}"), config))?;
        }
        Commands::ProtestMint { id, quote_id } => {
            emit(
                cli.json,
                &format!("Protest Mint for {}", cli.wallet),
                text(command::cmd_protest_mint(&app_state, &cli.wallet, &id, &quote_id).await?),
            )?;
        }
        Commands::ProtestSwap { id, commitment_sig } => {
            emit(
                cli.json,
                &format!("Protest Swap for {}", cli.wallet),
                text(
                    command::cmd_protest_swap(&app_state, &cli.wallet, &id, &commitment_sig)
                        .await?,
                ),
            )?;
        }
        Commands::ProtestMelt { id, quote_id } => {
            emit(
                cli.json,
                &format!("Protest Melt for {}", cli.wallet),
                text(command::cmd_protest_melt(&app_state, &cli.wallet, &id, &quote_id).await?),
            )?;
        }
        Commands::MigrateRabid => {
            emit(
                cli.json,
                &format!("Migrate Rabid for {}", cli.wallet),
                command::cmd_migrate_rabid(&app_state, &cli.wallet).await?,
            )?;
        }
        Commands::RunJobs => {
            let ok = command::cmd_run_jobs(&app_state).await?;
            emit(
                cli.json,
                &format!("RunJobs for {}", cli.wallet),
                (ok.to_string(), json!({"ok": ok})),
            )?;
        }
        Commands::CheckToken { token } => {
            emit(
                cli.json,
                &format!("Checking token for {}", cli.wallet),
                text(is_valid_token(&token)?.to_string()),
            )?;
        }
        Commands::CheckRabidOffline { id } => {
            let rabid = app_state.wallet_mint_is_rabid(id.clone()).await?;
            let offline = app_state.wallet_mint_is_offline(id.clone()).await?;
            emit(
                cli.json,
                &format!("Check Rabid/Offline for {} and wallet {id}", cli.wallet),
                (
                    format!("Rabid: {rabid}, Offline: {offline}"),
                    json!({"rabid": rabid, "offline": offline}),
                ),
            )?;
        }
        Commands::EditTxMemo {
            id,
            tx_id,
            new_memo,
        } => {
            emit(
                cli.json,
                &format!("Edit Tx Memo for {}", cli.wallet),
                text(
                    command::cmd_edit_tx_memo(&app_state, &cli.wallet, &id, &tx_id, &new_memo)
                        .await?,
                ),
            )?;
        }
        Commands::AddContact {
            network,
            name,
            node_id,
        } => {
            emit(
                cli.json,
                &format!("Add Contact for {}", cli.wallet),
                text(
                    command::cmd_add_contact(&app_state, &cli.wallet, network, &node_id, &name)
                        .await?,
                ),
            )?;
        }
        Commands::EditContact {
            network,
            contact_id,
            node_id,
            email,
            name,
            company,
        } => {
            emit(
                cli.json,
                &format!("Edit Contact for {}", cli.wallet),
                text(
                    command::cmd_edit_contact(
                        &app_state,
                        &cli.wallet,
                        network,
                        &contact_id,
                        &node_id,
                        &email,
                        &name,
                        &company,
                    )
                    .await?,
                ),
            )?;
        }
        Commands::DeleteContact {
            network,
            contact_id,
        } => {
            emit(
                cli.json,
                &format!("Delete Contact for {}", cli.wallet),
                text(
                    command::cmd_delete_contact(&app_state, &cli.wallet, network, &contact_id)
                        .await?,
                ),
            )?;
        }
        Commands::GetContact {
            network,
            contact_id,
        } => {
            emit(
                cli.json,
                &format!("Get Contact for {}", cli.wallet),
                text(
                    command::cmd_get_contact(&app_state, &cli.wallet, network, &contact_id).await?,
                ),
            )?;
        }
        Commands::ListContacts {
            network,
            search_term,
        } => {
            emit(
                cli.json,
                &format!("List Contacts for {}", cli.wallet),
                text(
                    command::cmd_list_contacts(&app_state, &cli.wallet, network, &search_term)
                        .await?,
                ),
            )?;
        }
        Commands::CreateShareablePaymentRequest { id, amount } => {
            emit(
                cli.json,
                &format!("Create Shareable Payment Request for {}", cli.wallet),
                text(
                    command::cmd_create_shareable_payment_request(
                        &app_state,
                        &cli.wallet,
                        &id,
                        amount,
                    )
                    .await?,
                ),
            )?;
        }
        Commands::PaySharedPaymentRequest { id, payment_req } => {
            emit(
                cli.json,
                &format!("Pay Shared Payment Request for {}", cli.wallet),
                text(
                    command::cmd_pay_shared_payment_request(
                        &app_state,
                        &cli.wallet,
                        &id,
                        &payment_req,
                    )
                    .await?,
                ),
            )?;
        }
        Commands::RequestPaymentFromContact {
            id,
            contact_id,
            amount,
        } => {
            emit(
                cli.json,
                &format!("Request Payment Requests for {}", cli.wallet),
                text(
                    command::cmd_request_payment_from_contact(
                        &app_state,
                        &cli.wallet,
                        &id,
                        &contact_id,
                        amount,
                    )
                    .await?,
                ),
            )?;
        }
        Commands::RequestPaymentFromNodeId {
            id,
            node_id,
            amount,
        } => {
            emit(
                cli.json,
                &format!("Request Payment Requests for {}", cli.wallet),
                text(
                    command::cmd_request_payment_from_node_id(
                        &app_state,
                        &cli.wallet,
                        &id,
                        &node_id,
                        amount,
                    )
                    .await?,
                ),
            )?;
        }
        Commands::SubscribeToPaymentRequests { id } => {
            emit(
                cli.json,
                &format!("Subscribe to Payment Requests for {}", cli.wallet),
                text(command::cmd_subscribe_to_prs(&app_state, &cli.wallet, &id).await?),
            )?;
        }
        Commands::ListPaymentRequests { id } => {
            emit(
                cli.json,
                &format!("List Pending Payment Requests for {}", cli.wallet),
                text(command::cmd_list_prs(&app_state, &cli.wallet, &id).await?),
            )?;
        }
        Commands::GetPaymentRequest { id, payment_req_id } => {
            emit(
                cli.json,
                &format!("Get Pending Payment Request for {}", cli.wallet),
                text(command::cmd_get_pr(&app_state, &cli.wallet, &id, &payment_req_id).await?),
            )?;
        }
        Commands::PayPaymentRequest { id, payment_req_id } => {
            emit(
                cli.json,
                &format!("Pay Pending Payment Request for {}", cli.wallet),
                text(command::cmd_pay_pr(&app_state, &cli.wallet, &id, &payment_req_id).await?),
            )?;
        }
        Commands::RejectPaymentRequest { id, payment_req_id } => {
            emit(
                cli.json,
                &format!("Reject Pending Payment Request for {}", cli.wallet),
                text(command::cmd_reject_pr(&app_state, &cli.wallet, &id, &payment_req_id).await?),
            )?;
        }
        Commands::CancelPaymentRequest { id, payment_req_id } => {
            emit(
                cli.json,
                &format!("Cancel Pending Payment Request for {}", cli.wallet),
                text(command::cmd_cancel_pr(&app_state, &cli.wallet, &id, &payment_req_id).await?),
            )?;
        }
    }

    Ok(())
}

const LOGO: &str = r#"
______ _ _                    _ _ _     _    _       _ _      _   
| ___ (_) |                  | (_) |   | |  | |     | | |    | |  
| |_/ /_| |_ ___ _ __ ___  __| |_| |_  | |  | | __ _| | | ___| |_ 
| ___ \ | __/ __| '__/ _ \/ _` | | __| | |/\| |/ _` | | |/ _ \ __|
| |_/ / | || (__| | |  __/ (_| | | |_  \  /\  / (_| | | |  __/ |_ 
\____/|_|\__\___|_|  \___|\__,_|_|\__|  \/  \/ \__,_|_|_|\___|\__|
"#;
