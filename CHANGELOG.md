# Unreleased

* Nostr offsets and queued messages, payment requests and mint, melt and melt commitment records are stored as versioned borsh, encrypted where they hold secrets or message content (breaking DB change: migration 0006; a legacy row that cannot be converted moves, encrypted, to a `<table>_quarantine` table)
* Add a per-event push claim (`NostrRepository::claim_push_event`, `renew_push_claim`, `complete_push_claim`, `release_push_claim`, `record_push_receipt`, `due_push_retries`) that the live Nostr listener, a push and catch-up all reclaim through, so one event is reclaimed once (breaking DB change: migration 0008 adds a `<wallet>_push_claim` table and records already processed events as completed claims); a claim belongs to the run that took it, blocks others for 120 seconds and is renewed every 30 seconds while its reclaim runs; a failed reclaim is retried with a delay doubling from 60 seconds to one day and given up after 16 attempts
* Add `wallet_subscribe_to_events`, which calls back with a `WalletEventResponse` (`wallet_id`, `WalletEventKind`, optional `id`) after a change to a wallet's balance, transactions, payment requests or the wallet list; `Resync` means events were dropped, so re-fetch everything
* Faster `wallet_refresh_txs`, `wallet_list_txs` and proof listings: batched `post_check_state`, cached keysets and new proof and transaction indices (breaking DB change)
* `wallet_check_pending_melt_commitments` protests every melt commitment inside the protest window, including melts that already returned a txid; a melt commitment is deleted only when its protest answers `Resolved`
* Add `AppState::handle_push`, which in every wallet whose Nostr key is the push's `recipient` reclaims the pushed gift wrap and the ones whose reclaim is due for retry by id, then catches up on gift wraps of the last 7 days, and fails with `Error::PushedEventNotFound` when the pushed event is neither found nor already reclaimed; add `AppState::wallet_retry_push_reclaims`, which `run_jobs` calls so a failed reclaim is retried without another push, and a due retry no relay returns backs off like a failed one; `TransportApi` gains `fetch_gift_wraps`, `fetch_gift_wraps_since` and `decode_gift_wrap`; `register_push_token` and `unregister_push_token` reach every relay of the wallet; registration succeeds when one accepts, unregistration only when all do
* Add `handle_push` (`HandlePushRequest` with the `event_id`, `recipient` and `kind` of the push data), `wallet_register_push_token` and `wallet_unregister_push_token` (`WalletPushTokenRequest`, `PushPlatform`) to the FFI; an unparsable push field fails with `WalletErrorCode::InvalidEventId`, a pushed event no relay returns with `WalletErrorCode::PushedEventNotFound`
* Add the `bcr-wallet-push` crate (`unwrap_and_classify`, `is_authentic_sender`, `decrypt_push_preview` and the C exports `bcr_push_preview` and `bcr_push_preview_free`); the wallet's Nostr decoding and sender check go through it with no change in behaviour. The preview gives type-specific text, the kind and the amount only for an event of at most 64 KiB whose payload has the wallet's full layout and whose claimed sender is the authenticated NIP-17 seal sender on the wallet's network; everything else, including a cdk18 payment, which names no sender, gives the generic text. Anyone can send a well-formed payment, so the amount is the sender's claim until the wallet has reclaimed the proofs at the mint, and the text says "Incoming payment", not that it was received
* Add `decrypt_push_preview` (`DecryptPushPreviewRequest`, `PushPreviewResponse` with `title`, `body`, `kind` and `amount`) and `nostr_secret_key_for_mnemonic` (`NostrSecretKeyForMnemonicRequest`, `NostrSecretKeyForMnemonicResponse` with `npub` and `secret_key`) to the FFI, so the app can share a wallet's Nostr key with the iOS notification extension; the key also encrypts the wallet's stored proofs, so it must never travel with the database file
* Add `wallet_sync_once` (`WalletSyncRequest` with the `WalletFfiConfig` and a `timeout_secs`, `WalletSyncResponse` with `transactions`, `payment_requests` and `timed_out`), `AppState::sync_once` and `AppState::shutdown`: it reclaims the gift wraps the wallets missed through the push claim (so a wrap that `handle_push` or the live listener took is not reclaimed twice) and returns the ids of the transactions and payment requests it created; relay fetches stop at the timeout, a reclaim already started finishes; with an initialized wallet runtime it syncs through it, otherwise it opens the database through the new `AppState::open`, which loads the wallets without starting their Nostr listeners so that every missed event is reclaimed by the sync and reported and falls back to the stored mint configuration of a wallet whose mint has not answered by the timeout, and closes the database again, which fails while another process holds the database; `init_wallet_ffi` and another sync wait for it
* `handle_push` rejects a `HandlePushRequest` whose `kind` is not 1059 (gift wrap) as a bad request
* A Nostr fetch that no relay answered fails with `Error::Network` instead of returning no events; a gift wrap the wallet cannot decode no longer advances the stored Nostr offset, and catch-up covers the 7 days before now even after a gift wrap dated in the future
* A reclaim or a received payment repeated after an interruption no longer duplicates its transaction: the reclaim transaction's id derives from the reclaimed one, and an incoming Nostr event whose transaction is already stored returns that transaction
* The iOS preview ships as its own pod `bcr_wallet_push` (`ios/bcr_wallet_push.podspec`), separate from the Flutter plugin pod `wallet_ffi`
* **Breaking (build):** `wallet_ffi` is built by a Dart build hook (`hook/build.dart`, native assets) instead of cargokit, CocoaPods and the plugin's platform folders, so it supports Swift Package Manager by no longer being an iOS/macOS plugin (#389). No Dart or Rust API changes. Consuming apps must:
    * use Flutter 3.50.0 or newer and have rustup installed for local builds; the hook installs the Rust version and targets pinned in `crates/bcr-wallet-ffi/rust-toolchain.toml` (Android builds also need NDK r27+)
    * drop `wallet_ffi` from CocoaPods: `pod install` no longer finds a `wallet_ffi` pod, and an app with no other CocoaPods plugin can delete its `Podfile`, `Podfile.lock` and CocoaPods CI setup
    * opt into precompiled binaries with `hooks: user_defines: wallet_ffi: use_precompiled_binaries: true` in the app `pubspec.yaml`; `cargokit_options.yaml` and `CARGOKIT_USE_PRECOMPILED_BINARIES` are ignored
    * declare at least iOS 15 and macOS 13 as deployment targets: Flutter builds the library for those versions whatever the app declares
    * call `RustLib.init()` without `externalLibrary`: on iOS and macOS the library is now an embedded `wallet_ffi.framework` that Flutter does not link into the app, so `ExternalLibrary.process(...)` finds no symbols
    * if your git config rewrites GitHub HTTPS URLs to SSH, run `cargo fetch` once from a normal shell before a local build: the hook gets no `SSH_AUTH_SOCK`, so cargo cannot fetch git dependencies over SSH inside it
    * expect `dart run` to run the hook for the host whenever the program's dependency graph includes `wallet_ffi`: any script in the app does, a package executable only if its package depends on `wallet_ffi` (`build_runner` does not); on Linux or Windows (no binaries published) that needs rustup and compiles the Rust library for minutes
* The release profile strips only debug info (`strip = "debuginfo"`, was `"symbols"`), so the library keeps function names for crash symbolication: the dSYM Flutter writes for an iOS archive resolves wallet functions again. App size is unchanged on iOS and Android, because Flutter and the Android Gradle plugin strip the copy they package; precompiled downloads are larger (about 3.4 MB more per Apple dylib); a Linux desktop build ships the library unstripped, with symbol names: this library grows by about 3.7 MB (13.90 MB to 17.56 MB on Linux x86_64; the Bitcredit-Core example's bundle grew by 4.5 MB)
* Precompiled binaries (`cd_precompiled.yml`, built by `tool/precompile_binaries.dart`) are dynamic libraries for iOS 15+, macOS 13+ (new) and Android API 24+ (was 27; `i686-linux-android` dropped, Flutter no longer builds it), still Ed25519-signed under the same key in `precompiled_binaries.yaml`; binaries published for earlier versions are not reused
    * the crate hash now covers every file in each workspace crate's directory (not only `src/`, `Cargo.toml` and `build.rs`) plus `.cargo/config.toml`, byte for byte except that CRLF counts as LF in UTF-8 text, so a change such as a new migration file or a removed final newline can no longer reuse a binary built without it; this changes every crate hash, so no binary published before this change is reused
    * a local cargo build re-runs when any hashed file changes, including the root `Cargo.toml`, `Cargo.lock`, `.cargo/config.toml` or another crate's manifest (before, only added files or cargo's own dep-info triggered a rebuild, so a profile change could leave the previous library in place)
    * a soft static link preference (`preferStatic`) gets the dynamic library on both the download and the cargo path; a strict static request still fails
    * downloads reject a signature over 4 KiB or a library over 256 MiB; the last hook log line is `Using precompiled binary <url>, downloaded now (...)`, `... reused from the verified cache (...)` or `Built wallet_ffi for <target> with cargo (...)`
    * Android binaries are linked with NDK 28.2.13676358 (Flutter 3.50's default), pinned in `cd_precompiled.yml` instead of the runner's latest NDK
    * a stalled or failing download (timeout, HTTP 429 or 5xx) is retried, then the hook builds with cargo instead of hanging the app build

# 0.9.17

* Add support for dotted compileSdkVersion values in cargokit, so e.g. android-33.5 also works
* update to latest bcr-common and adapt to new bcr-common::ecash::CurrencyUnit

# 0.9.16

* `wallet_protest_mint`, `wallet_protest_swap` and `wallet_protest_melt` no longer start the rabid migration when the answer is `Rabid`; `run_jobs` and `purse_migrate_rabid` still do
* Mint calls time out (5 seconds to connect, 30 seconds per request) instead of hanging; a timed-out melt leaves its inputs pending for `wallet_recover_pending_stale_proofs` to settle
* Amounts supplied by a mint that overflow or underflow (`wallet_check_pending_mints`, `wallet_balance`, melts and sends) return an error instead of panicking
* `wallet_restore` matches outputs by blinded message instead of position, skips unexpected outputs and check states instead of aborting, and stores a proof the mint returns no state for as pending
* `wallet_migrate_rabid` (`purse_migrate_rabid`) no longer write-locks the rabid wallet: it swaps in a wallet rebuilt on the substitute; calls that move proofs wait for it, reads such as `wallet_balance` do not

# 0.9.15

* A swap whose inputs the mint rejects (already spent, reserved by another commitment or invalid), that resumes a stored commitment or that fails before sending its commitment gives back the seed counters it reserved, and a failed attestation no longer reserves any, so repeated failed receives no longer push restore past its gap limit (adds `PocketRepository::release_counter`)
* An interrupted offline intermint receive completes when the token is received again: the offline exchange key is derived from the wallet seed and the token's proofs, so a retry sends the same request
* `wallet_migrate_rabid` swaps the exchanged proofs into a keyset the substitute created during the exchange instead of failing with `MigrationIncomplete`
* The 12 words default for `generateRandomMnemonic` is now a restriction (for compatibility with E-Bill)
    * `generateRandomMnemonic` has no `length` parameter anymore, it defaults to 12
* `wallet_protest_mint`, `wallet_protest_swap` and `wallet_protest_melt` start the rabid migration when the answer is `Rabid`, and a resolved melt protest settles the melt's inputs as spent; `run_jobs` retries the migration
* Onchain melt transactions store their `quote_id`, so `wallet_protest_melt` can be called with it by hand


# 0.9.14

* Online intermint exchanges store an encrypted exchange record (refund key, alpha inputs, premints, locktime) before the lock swap and keep its commitment until the locked proofs are stored (DB change, no migration needed: adds the pocket DB `exchange_records` table and appends a `ForeignMintProofReason::ExchangeRefund { alpha_url }` variant, so existing entries decode unchanged)
* `run_jobs` refunds every exchange past its locktime as foreign mint proofs of its alpha, settling an unanswered lock swap by restore or protest first
* `reclaim_foreign_mint_proofs` reaches an exchange refund's alpha by its stored URL and drops proofs the mint reports spent
    * If the batch fails it reclaims each proof alone, dropping a proof the mint rejects while it accepts another
* Added filtered logging
* Start listening to and processing Nostr messages AFTER all initialization completed (especially restore)
* Upgrade bcr-common and use new ecash types
* Add endpoint `wallet_request_payment_from_node_id` with `WalletRequestPaymentFromNodeIdRequest` as input
* Make wallet state deterministic and race-safe, `wallet_check_pending_mints` records each mint once
* Reserve keyset counters in a single atomic redb transaction so concurrent swaps never reuse secrets
* Send payment request reject and cancel over Nostr with event `PaymentRequestAction` (#298)
    * `wallet_subscribe_to_payment_requests` also fires on the other party's cancel or reject
* Check incoming Nostr events against the authenticated sender and the wallet's network
* Add `state`, `direction`, `history` and `paid_tx_id` to `PaymentRequest` (breaking API change)
* Replace cdk18 payment requests with node id payment requests (breaking API change)
    * Remove `wallet_prepare_payment`, `wallet_prepare_payment_request` and `Cdk18PaymentRequest`
    * Rename `PaymentType::Cdk18` to `PaymentType::PaymentRequest`, also used instead of `Contact` for payment request payments (breaking DB change)
    * `PaymentRequest.node_id` is optional, paying a payment request no longer needs a contact
    * Add `payment_request_id` to `WalletCreateShareableRemotePaymentResponse`, pass it to `wallet_check_received_payment`
    * `wallet_check_received_payment` returns as soon as the request is paid, requests paid by older wallets stay `Pending`
    * Legacy cdk18 payments are still received and retried for one more release
* Add API to pay a node id without adding a contact
    * Add endpoint `wallet_prepare_pay_to_node_id` with `WalletPreparePaymentByNodeIdRequest` as input
    * Add endpoint `wallet_pay_to_node_id` with `WalletPaymentByNodeIdRequest` as input
    * `wallet_prepare_pay_payment_request` rejects a request in a unit other than the wallet's
* `wallet_receive_token` and `is_valid_token` reject tokens over 128 KiB or with duplicate proofs, `wallet_receive_token` no longer logs the token
* Validate onchain melt quotes and restore responses (requested outputs, check states) returned by the mint
* `restore_wallet` skips restored proofs that fail verification (DLEQ, keyset, amount) instead of storing them, and advances the keyset counter past every index the mint signed
* A swap retry resumes its stored commitment instead of committing new outputs over the same inputs, and a swap keeps its commitment until its proofs are stored (#372)
    * `wallet_check_pending_commitments` replays, restores or protests an expired commitment instead of deleting it (unless it has no input proofs and restores nothing), and one failing record no longer stops the others
    * A swap commitment stores its input proofs as `StoredCommitment::V2`, so a receive's commitment can be resumed or protested without the sender's proofs in the proof table (DB change, no migration needed)
    * An offline payment's substitute swap change is seed-derived instead of random, so a restore can find it
* An offline exchange rejects issued proofs the wallet can't spend alone before their locktime: locked to another key, refundable by anyone but the substitute, or missing the offline exchange tag
* `wallet_migrate_rabid` can resume a partly finished migration, else fails with `MigrationIncomplete` (DB change, no migration needed: adds the pocket DB `migration_journal` table)
* `wallet_reclaim_tx` reclaims a payment left pending during a migration at the substitute

# 0.9.13

* Add a global `--json` flag to the CLI: every command prints one JSON document to stdout, so it can be driven by scripts and tests
    * Logs and human-readable output now always go to stderr, leaving stdout for the JSON
* Upgrade Dependencies
    * nostr, reqwest, bcr-common most notably
* Upgrade gradle version and cargokit
* Upgrade flutter-rust-bridge codegen
* Add API to rename existing Wallets
    * Add endpoint `wallet_rename` with `WalletRenameRequest` as input
* Expose `run_jobs` API to ffi
* migrate from `chrono` to `time`

# 0.9.12-hotfix1

* Fix an issue where a failed swap before restore would impede restoration

# 0.9.12

* Sign offline exchange requests with the ephemeral wallet key, binding alpha id, offline evidence digest, proof fingerprints, hash locks and wallet pubkey
* Match issued substitute proofs to their secret by hash lock instead of response order
* Offline exchange requires a mint on the same bcr-common revision (breaking API change)
    * The wallet needs `evidence_digest` in the offline response, older mints don't send it
    * `OfflineExchangeRequest` now carries a required `wallet_signature`, older wallets can't call newer mints
* Fix `wallet_subscribe_to_payment_requests` holding on to it's read-lock during the whole period
* Fix melt URL after migrate rabid (#302)

# 0.9.11

* Implement v5 token validation for network

# 0.9.10

* Store change from offline-tokens into a temporary-foreign-mint-proof-storage
    * these foreign-mint-proofs are regularly attempted to reclaim in a job
* Use new Token format from bcr-common and use latest bcr-common

# 0.9.9

* Fix Onchain Mint to not accrue swap fees (just unblind signatures and store them)
* Add validation to disallow 0 network fee for melting
* Add endpoints to create a shareable payment request and to pay such a request
    * `wallet_create_shareable_remote_payment_request`
        * takes `wallet_id`, `amount`, `description`
        * returns a string (base58 encoded, borsh-serialized payment request)
    * `wallet_prepare_pay_shared_payment_request`
        * takes `wallet_id`, `payment_request` (the string from above)
        * parses the request and prepares the given payment
        * returns `payment_summary`
    * `wallet_pay_shared_payment_request`
        * takes `wallet_id`, `payment_request_id` (the string from above)
        * executes the payment
    * In the case of a shareable payment request, no payment request is actually persisted in the wallet

# 0.9.8

* Rework Contacts
    * Fields
        * id is now a `Uuid`
        * node_id is an `Option<NodeId>`
        * add email as an `Option<Email>`
        * name is an `Option<Name>`
        * add company as an `Option<Name>`
        * Either company, or name have to be set
        * Either node_id, or email have to be set
        * For `edit_contact`
            * All fields have to be provided
            * To delete a field, send it as `None`
            * To set a field, send it as `Some(new_value)`
    * Contacts are now on `purse` level instead of on `wallet` level and are persisted per `btc_network`
        * there is a contact book for each btc network
    * DB migration & versioning for contacts
    * It would be good to add all clowder-relays (wildcat0-n) to the wallet config
* Payment Request functions and pay by contact take a `Uuid` (the contact id) now
    * Contacts have to have a `node_id` to be eligible for `pay_to_contact` or `request_payment_from_contact`
* Expose functionality to send a private, encrypted payment to an existing contact via Nostr
    * `wallet_prepare_pay_to_contact` - taking a contact_id, amount and description
    * `wallet_pay_to_contact` - taking a payment request id
* Separate `fees` in `Transaction` and `PaymentSummary` to contain different types of fees
    * `swap` - swap fee
    * `network` - network fee (e.g. bitcoin miner fee)
    * `melt` - melt fee

# 0.9.7

* Wallet name is now only unique per btc network
* Add API to set dev_mode dynamically (without restart)
    * `wallet_set_dev_mode` - dynamically sets dev-mode
        * but of course the caller needs to remember, so the next time the app is started, dev-mode is set as well
* Improve Mint Client Errors
* Don't send dleq proofs on same-mint swaps to avoid giving up a blinding factor unnecessarily
* Fix offline substitute pay by token for attestation, multi-keysets and fees
* Add a Database migration scheme
* Migrate Proofs persistence to be versioned, encrypted and borsh-serialized 
* Migrated DB models to versioned payload, borsh serialization and in some cases encryption at rest
    * purse: versioned & borsh
* Rework Transaction Data Model
    * API changes:
        * id is now a `Uuid`
        * rename `tx_id` to `btc_tx_id`
        * rename `contact` to `contact_node_id`
        * add `payment_request_id`
        * add `linked_txs` - a list of linked transactions for this transaction
    * Use a custom `Transaction` data model internally and phase out the `cashu` one
        * TransactionId across the whole stack is now a `Uuid`
    * Implement database migration to this new model
    * Rework `reclaim` code paths to create two linked transactions instead of overwriting one
* Rework Melt Flow
    * Add `esplora_base_urls` to config (similar to E-Bill)
    * Changed melt limit to `546` (dust limit)
    * Add endpoint `wallet_estimate_melt` that takes `wallet_id` and `amount`
        * Returns a `WalletEstimateMeltResponse`
            * `tx_vsize` - estimated size of the tx
            * `fee_rates` - list of fee rates for `target_blocks` -> `sat_per_vb`
            * `melt_fee` - absolute amount of melt fee for the given amount
            * `melt_fee_ppk` - melt fee in ppk (parts per thousand)
    * Add fields `network_fee` and `melt_fee` to `wallet_prepare_melt`
        * These have to be set based on the estimation response
    * Add endpoint `check_btc_tx_status` that takes a `btc_tx_id` and a `bitcoin_network`
        * Returns a `BtcTransactionStatus` with
            * `tx_id` - the Transaction ID
            * `bitcoin_network` - the btc network
            * `receivers` - the receiver `address`es of the transaction with their `amount`s
            * `fee` - the fee in sat
            * `confirmations` - the amount of confirmations (0 for unconfirmed)
            * `Option<confirmation_tstamp>` - the block time of the confirmation if it's confirmed

# 0.9.6

* Fix being able to set a wallet name for wallet-ffi - `CreateWalletRequest` now has a `name` field

# 0.9.5

* Improve Nostr Setup
    * Add a deduplication table
    * Decouple Wallet code from Nostr code
    * Fix nostr key derivation to match wallet's & E-Bill's
    * Add a retry-mechanism
    * Expose nostr connection status to frontend
    * Synchronize with published relay-list
    * Add a background-receiver for incoming nostr payments 
* Add Contact CRUD API
    * Contacts have a `node_id` and a `name`
    * `add_contact`
    * `edit_contact`
    * `delete_contact`
    * `get_contact`
    * `list_contacts` with an optional, case-insensitive search-term
* Add functionality to send a private, encrypted payment to an existing contact via Nostr
    * `wallet_prepare_pay_to_contact` - taking a node_id, amount and description
    * `wallet_pay_to_contact` - taking a payment request id
* Add `node_id` to `WalletInfo`
* Add endpoint to get `node_id`
* Add API for remote payment requests via Nostr
    * `wallet_request_payment_from_contact` - sends a payment request to a contact
    * `wallet_list_payment_requests` - returns a list of payment requests, filterable by direction and state (empty states = all are returned)
    * `wallet_subscribe_to_payment_requests` - the caller can subscribe to incoming payment requests to react to them
    * `wallet_get_payment_request` - returns the details of a given payment request
    * `wallet_pay_payment_request` - pay a pending incoming payment request
    * `wallet_reject_payment_request` - reject payment of a pending incoming payment request
    * `wallet_cancel_payment_request` - cancel a pending outgoing payment request
* Rename `PaymentRequest` to `Cdk18PaymentRequest`
    * `PaymentRequest` is the remote payment request

# 0.9.4

* Fetch the Beta attestation before swap/melt and bind it into the commitment instead of the execution request
* Fix commitment for intermint exchange
* Fix keysets for online intermint exchange
* Update bcr-common and remove support for cashuB tokens
* Fix intermint exchange fees
* Fix dealing with new keysets when doing intermint exchanges
* Fix migrate rabid

# 0.9.3

* Adapt `wallet_get_transactions` to be filtered and paged - takes filters, sorting and a limit and can be progressed using a returned cursor
    * Can be filtered by `payment_type`, `status`, `direction` and a range for `timestamp`
    * Can be sorted by `timestamp` and `amount` ascending and descending
    * There is a `limit`, to set the amount of items returned, clamped between 5 - 100 per call
    * A `TransactionCursor` is returned per call, which can be passed into the next request to get the next page
        * if the `next_cursor` is empty, all results have been returned
* Add a `fees_by_month` field to the result of `wallet_get_transactions`, which sums up the fees for the distinct months present in the returned transactions by UTC time, sorted descending
* Switch melts to a single-leaf transaction id (breaking API change)
    * Melt APIs now return a single `bitcoin::Txid` instead of a `MeltTx` struct with `alpha_txid`/`beta_txid`
    * Transaction metadata uses a single `btc_tx_id` key, replacing `btc_alpha_tx_id` and `btc_beta_tx_id`
* Add endpoint `wallet_get_info` that returns the name, btc network, default mint URL and nostr relays of a wallet by id

# 0.9.2

* API & DB Breaking Change!
* Add support for multiple wallets
    * `default_mint_url`, `bitcoin_network`, `mnemonic`, `nostr_relays` are now wallet-specific, not application-specific
    * `WalletFfiConfig` now takes a `HashMap<WalletId, Mnemonic>` where existing wallets need to be added with their ids and `mnemonics`
    * Wallet functions are not called with a wallet index anymore, but with the `wallet_id`
    * The `wallet_id` is the hashed seed (of the `mnemonic`) + `bitcoin_network`
        * This means a combination of `mnemonic` + `bitcoin_network` is unique
    * To get the `wallet_id` and a random `mnemonic` before creating a wallet on a given `bitcoin_network`, you can use the `generate_random_mnemonic` call, which now returns the `wallet_id` and the `mnemonic`
    * To get the `wallet_id` for a given `mnemonic` and `bitcoin_network`, you can call `wallet_id_for_mnemonic_and_network`
    * The Wallet ID must be unique per application
    * The Wallet Name must be unique per application
    * `wallet_delete` now properly deletes all tables of the given wallet
    * Nostr clients are now running per-wallet, instead of one per application
* Add proper error logging to external mint calls
* Upgrade dependencies
* Upgrade to latest bcr-common
* Implement Melt Fees
* Small Performance Optimizations
* Use Capped Smallest-First Coin Selection
* Add Issuance Attestation for Melts and Swaps
* Add `wallet_edit_transaction_memo` for editing transactions memos
* Change minimum amount for melting to 2000

# 0.9.1

* Add `code` to `WalletError` for ffi
* Fix fee for minting

# 0.9.0

* Updated to newest bcr-common
* Add protest mint flow via `POST /v1/protest/mint` (Resolved/Rabid)
    * Breaking change: `store_mint`/`load_mint` now include `content` and `commitment`; existing pending mints won't deserialize
* Change default mint and relays
* Improve Payment Request Reliability & Performance
    * Remove `initial_delay` and `check_interval` parameters
    * We now use a long-running subscription and listen to it when receiving payments only, which is much more efficient
    * `check_received_payment` returns a `cancel_token` and takes a `result_callback`
        * This way, the caller can control, when to cancel a payment request asynchronously
* Expose `InsufficientFunds` error as `bad request`
* Remove the concept of a `credit` currency (fully backwards breaking)
    * Remove credit pocket
    * Remove unit from API
    * Remove the concept of redemption
* Add job and endpoint for `wallet_recover_pending_stale_proofs`, which recovers proofs which are stale after a failed operation
* Remove cdk MintConnector
* Add `dev_mode` field in config
* Add Endpoint `wallet_dev_mode_get_detailed_balance` that returns a listing of funds for each keyset with the expiry of the keyset
* Return `debit`, `credit` and `total` from balance
* Implement basic Fees and Coin Selection

# 0.8.2

* Check Rabid and Migrate Rabid now also work with ConfiscatedRabid state

# 0.8.1

* Update minting flow - breaking database change for storing premint secrets during minting
* Persist alpha_tx_id and beta_tx_id for melts as per https://github.com/BitcreditProtocol/Clowder/pull/207 (breaking DB change)
    * replace `btc_tx_id` with optional `melt_tx` struct on `Transaction` (breaking API change)

# 0.8.0

* Refactoring (breaking DB and API changes)
    * Split into multiple crates
    * Add DB Tests
    * Move some types and utils to core, or where they belong
    * Restructure purse/wallet/pocket and mint code
        * Mods for wallet, purse and mint
        * Move traits to their impls
        * Split up Wallet for structure
        * Move wallet specific functions directly to wallet, not going through purse
    * Add Purse Tests
    * Rework Errors structure
    * Clean up outer types a bit
* Move wallet-ffi to Wallet-Core repo
* Remove `clean_local_db` endpoint
* Improve FFI types

# 0.7.8

* Add `clowder_id`, `betas` and `mint_keysets` to `WalletConfig` (breaking DB change)
* Improve Offline functionality and performance
    * Clowder ID is fetched at wallet initialization and cached in DB
    * Betas are fetched at wallet initialization and cached in DB
    * Mint keysets are fetched at wallet initialization and cached in DB / refetched on-demand
* We always initialize Credit Sat Pocket now with `crsat`, even if the Mint doesn't have a credit keyset
* Add endpoints `wallet_mint_is_rabid` and `wallet_mint_is_offline` to check whether a wallet mint is rabid, or offline
* Removed `purse_migrate_rabid` from daily jobs - it now has to be called directly and returns a map of migrated wallets with their new mints
* Removed the check for `default_mint_url` to have to match the wallet - it's just logged now
* Implement a hacky demo-version of `offline_pay_by_token`, where the wallet can create a token even if the alpha mint is offline

# 0.7.7

* Fix Offline intermint exchange
* Fix DLEQs being set during restoration

# 0.7.6

* Fix intermint exchange

# 0.7.5

* Adapt to new Clowder URLs

# 0.7.4

* Add `is_valid_token` utility method to expose our token checking
* Fix Nostr event loop to not fail on invalid events
* Add Threshold for minting and melting

# 0.7.3

* Improve API for `wallet_check_received_payment` to give the caller more control
    * It now takes `initial_delay_sec`, `max_wait_sec` and `check_interval_sec` to control when to start polling, how often to poll and how long
* Fixed timestamp for receiving a nut-18 payment via Nostr, which used the randomized Nostr timestamp

# 0.7.2

* Add endpoints to refresh transactions and reclaim unspent funds
    * `wallet_refresh_tx(wallet_id, tx_id)` - refreshes a single transaction
    * `wallet_refresh_txs(wallet_id)` - refreshes all pending transactions of the given wallet
    * `wallet_reclaim_tx(wallet_id, tx_id)` - reclaims the funds from the given transaction
* Add `id` to Transaction Response
* Rename `CashedIn` to `Settled` (breaking DB Change)
* Removed `wallet_check_pending_melts` - since onchain melts execute immediately
* Add mint and melt
    * Add `wallet_prepare_melt` - prepares a melt, returns a payment summary
    * Add `wallet_melt` - executes the melt, returning a transaction id
    * Add optional `btc_tx_id` to `Transaction` - the Bitcoin transaction ID (e.g. from a melt operation)
    * Add optional `quote_id` to `Transaction` - the Mint quote ID (e.g. from a mint operation)
    * Add `wallet_mint` -  creates a mint request for the given amount, returns a mint summary, with the amount and BTC address to pay to
    * Add `wallet_check_pending_mints` - checks the open mint requests and attempts to mint them, if they were paid (Also called during the regular job runs)

# 0.7.1

* Remove `bcr-wallet-lib` in favor of `bcr-common::wallet` for `Token`
* Don't persist mnemonic anymore (breaking DB change)
* Improve locking performance

# 0.7.0

* Remove WASM
* Replace rexie (IndexedDB) with redb for persistence
* Add CLI client
* Add Pay by Token
* Fixed Nostr payment
* Add jobs for migrate_rabid and redeeming
* Remove Settings DB and replace with AppStateConfig
* Add an endpoint `wallet_list_txs` that returns all transactions for a wallet, sorted by timestamp descending
* Use mint_url, mnemonic, network from config and fail if wallet doesn't match
* Remove `get_wallets_names` endpoint

# 0.1.0

* Initial version
