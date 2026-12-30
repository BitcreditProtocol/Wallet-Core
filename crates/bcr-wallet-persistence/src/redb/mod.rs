pub mod contact;
pub mod migration;
pub mod mintmelt;
pub mod nostr;
pub mod payment_request;
pub mod pocket;
pub mod purse;
pub mod transaction;

use crate::error::Result;
pub use ::redb::Database;
use bcr_common::cashu::CurrencyUnit;
use bcr_wallet_core::types::Seed;
use bcr_wallet_core::util::keypair_from_seed;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

pub fn create_db(path: impl AsRef<Path>) -> Result<Database> {
    let db = Database::create(&path)?;
    Ok(db)
}

pub async fn build_pursedbs(
    _db_version: u32,
    db: Arc<Database>,
) -> Result<(
    purse::PurseDB,
    HashMap<bitcoin::Network, Arc<contact::ContactDB>>,
)> {
    // Execute Migrations for purse
    migration::migrate_purse(db.clone()).await?;

    let mut contact_dbs = HashMap::new();
    contact_dbs.insert(
        bitcoin::Network::Testnet,
        Arc::new(contact::ContactDB::new(
            db.clone(),
            bitcoin::Network::Testnet,
        )?),
    );
    contact_dbs.insert(
        bitcoin::Network::Testnet4,
        Arc::new(contact::ContactDB::new(
            db.clone(),
            bitcoin::Network::Testnet4,
        )?),
    );
    contact_dbs.insert(
        bitcoin::Network::Regtest,
        Arc::new(contact::ContactDB::new(
            db.clone(),
            bitcoin::Network::Regtest,
        )?),
    );
    contact_dbs.insert(
        bitcoin::Network::Signet,
        Arc::new(contact::ContactDB::new(
            db.clone(),
            bitcoin::Network::Signet,
        )?),
    );
    contact_dbs.insert(
        bitcoin::Network::Bitcoin,
        Arc::new(contact::ContactDB::new(
            db.clone(),
            bitcoin::Network::Bitcoin,
        )?),
    );

    let pursedb = purse::PurseDB::new(db)?;
    Ok((pursedb, contact_dbs))
}

pub async fn build_wallet_dbs(
    _db_version: u32,
    wallet_id: &str,
    unit: &CurrencyUnit,
    db: Arc<Database>,
    seed: Seed,
) -> Result<(
    transaction::TransactionDB,
    nostr::NostrDB,
    payment_request::PaymentRequestDB,
)> {
    let keys = keypair_from_seed(seed);

    // migrations reference pocket tables
    // They are ran when opening the wallet, not when opening each pocket
    let wallet_namespace =
        migration::collect_wallet_namespace(wallet_id.to_owned(), unit.to_owned(), keys);
    migration::migrate_wallet(db.clone(), wallet_namespace).await?;

    let txdb = transaction::TransactionDB::new(db.clone(), wallet_id)?;
    let nostrdb = nostr::NostrDB::new(db.clone(), wallet_id, keys)?;
    let pending_payment_requests_db = payment_request::PaymentRequestDB::new(db, wallet_id)?;

    Ok((txdb, nostrdb, pending_payment_requests_db))
}

pub fn build_pocket_dbs(
    wallet_id: &str,
    unit: &CurrencyUnit,
    db: Arc<Database>,
    seed: Seed,
) -> Result<(pocket::PocketDB, mintmelt::MintMeltDB)> {
    let keys = keypair_from_seed(seed);

    let pocketdb = pocket::PocketDB::new(db.clone(), wallet_id, unit, keys)?;
    pocketdb.release_leftover_reservations()?;
    let mintmeltdb = mintmelt::MintMeltDB::new(db, wallet_id, unit, keys)?;

    Ok((pocketdb, mintmeltdb))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ExchangeRecord, MigrationJournalHeader, MigrationJournalRepository, MintMeltRepository,
        PocketRepository, test_utils::tests::test_pub_key,
    };
    use ::redb::{
        Builder, ReadableDatabase, ReadableTable, TableDefinition, backends::InMemoryBackend,
    };
    use bcr_common::{
        cashu::{Amount, SecretKey},
        core_tests,
    };
    use bcr_wallet_core::types::{ForeignMintProof, ForeignMintProofReason};
    use std::collections::BTreeSet;

    fn test_database() -> Arc<Database> {
        Arc::new(
            Builder::new()
                .create_with_backend(InMemoryBackend::new())
                .unwrap(),
        )
    }

    fn test_seed() -> Seed {
        [1u8; 64]
    }

    fn migration_ids(db: &Database) -> BTreeSet<String> {
        let txn = db.begin_read().unwrap();
        let table = txn
            .open_table(TableDefinition::<&str, Vec<u8>>::new("migrations"))
            .unwrap();
        table
            .iter()
            .unwrap()
            .map(|entry| {
                let (key, _) = entry.unwrap();
                key.value().to_owned()
            })
            .collect()
    }

    #[tokio::test]
    async fn pocket_databases_are_isolated_by_unit() {
        let db = test_database();
        let wallet_id = "wallet-1";
        let seed = test_seed();
        let (sat, sat_mm) =
            build_pocket_dbs(wallet_id, &CurrencyUnit::Sat, db.clone(), seed).unwrap();
        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let proof =
            core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8u64)]).remove(0);

        let y = sat.store_new(proof.clone()).await.unwrap();
        assert_eq!(sat.reserve_counter(info.id, 3).await.unwrap(), 0);

        sat_mm
            .store_melt("sat-quote".to_owned(), None)
            .await
            .unwrap();
        let (eur, eur_mm) = build_pocket_dbs(wallet_id, &CurrencyUnit::Eur, db, seed).unwrap();

        assert!(eur.list_unspent().await.unwrap().is_empty());
        assert!(eur_mm.list_melts().await.unwrap().is_empty());
        assert_eq!(eur.reserve_counter(info.id, 2).await.unwrap(), 0);
        // Opening the EUR pocket does not release SAT's reservation
        assert_eq!(sat.reserve_counter(info.id, 0).await.unwrap(), 3);
        assert_eq!(sat.list_unspent().await.unwrap().get(&y), Some(&proof),);
        assert_eq!(
            sat_mm.list_melts().await.unwrap(),
            vec!["sat-quote".to_owned()],
        );

        // The journal is isolated between pockets
        sat.put(
            MigrationJournalHeader {
                substitute_url: "https://substitute.test".parse().unwrap(),
                substitute_clowder_id: test_pub_key(),
                alpha_id: test_pub_key(),
                evidence_digest: [0; 32],
            },
            vec![(y, SecretKey::generate())],
        )
        .await
        .unwrap();
        assert!(sat.load().await.unwrap().contains_key(&y));
        assert!(eur.load().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn stored_units_are_the_supported_ones_with_funds_or_an_open_exchange() {
        let db = test_database();
        let open = |wallet_id: &str, unit: CurrencyUnit| {
            build_pocket_dbs(wallet_id, &unit, db.clone(), test_seed())
                .unwrap()
                .0
        };
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let proofs = core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8u64)]);
        for (wallet_id, unit) in [
            ("wallet-1", CurrencyUnit::Sat),
            ("wallet-1", CurrencyUnit::Custom("crsat".to_owned())),
            ("wallet-1", CurrencyUnit::Custom("gbp".to_owned())),
            ("wallet-2", CurrencyUnit::Msat),
        ] {
            let pocket = open(wallet_id, unit);
            pocket.store_new(proofs[0].clone()).await.unwrap();
        }
        let record = ExchangeRecord {
            hash_lock: bitcoin::hashes::Hash::hash(b"open exchange"),
            refund_secret: bitcoin::secp256k1::SecretKey::from_slice(&[7; 32]).unwrap(),
            alpha_inputs: proofs.clone(),
            premints: HashMap::new(),
            alpha_url: "https://alpha.test".parse().unwrap(),
            alpha_clowder_id: test_pub_key(),
            locktime: 1_234,
            locked_proofs: None,
        };
        let hash_lock = record.hash_lock;
        let usd = open("wallet-1", CurrencyUnit::Usd);
        usd.store_exchange_record(record).await.unwrap();
        open("wallet-1", CurrencyUnit::Eur);

        let gbp = CurrencyUnit::Custom("gbp".to_owned());
        let stored = || pocket::PocketDB::stored_units(&db, "wallet-1").unwrap();
        let refunded = BTreeSet::from([CurrencyUnit::Sat, CurrencyUnit::Usd, gbp.clone()]);
        assert_eq!(stored(), refunded);
        let refund = ForeignMintProof {
            clowder_id: test_pub_key(),
            proof: proofs[0].clone(),
            reason: ForeignMintProofReason::ExchangeRefund {
                alpha_url: "https://alpha.test".parse().unwrap(),
            },
        };
        let y = usd.store_foreign_mint_proof(refund).await.unwrap();
        usd.delete_exchange_record(hash_lock).await.unwrap();
        assert_eq!(stored(), refunded);
        usd.delete_foreign_mint_proofs(test_pub_key(), vec![y])
            .await
            .unwrap();
        assert_eq!(stored(), BTreeSet::from([CurrencyUnit::Sat, gbp]));
    }

    #[tokio::test]
    async fn opening_an_additional_pocket_does_not_run_migrations() {
        let db = test_database();
        let wallet_id = "wallet-1";
        let seed = test_seed();

        build_wallet_dbs(1, wallet_id, &CurrencyUnit::Sat, db.clone(), seed)
            .await
            .unwrap();
        let before = migration_ids(db.as_ref());
        assert!(!before.is_empty());

        build_pocket_dbs(wallet_id, &CurrencyUnit::Sat, db.clone(), seed).unwrap();
        build_pocket_dbs(wallet_id, &CurrencyUnit::Eur, db.clone(), seed).unwrap();
        assert_eq!(migration_ids(db.as_ref()), before);
    }

    #[tokio::test]
    async fn existing_sat_wallet_storage_reopens_unchanged() {
        let db = test_database();
        let wallet_id = "wallet-1";
        let seed = test_seed();
        let unit = CurrencyUnit::Sat;
        let keys = keypair_from_seed(seed);

        // legacy creation
        migration::migrate_wallet(
            db.clone(),
            migration::collect_wallet_namespace(wallet_id.to_owned(), unit.clone(), keys),
        )
        .await
        .unwrap();

        let (info, keyset) = core_tests::generate_random_ecash_keyset();
        let proof =
            core_tests::generate_random_ecash_proofs(&keyset, &[Amount::from(8u64)]).remove(0);
        let y = {
            let old_pocket = pocket::PocketDB::new(db.clone(), wallet_id, &unit, keys).unwrap();
            let old_mintmelt =
                mintmelt::MintMeltDB::new(db.clone(), wallet_id, &unit, keys).unwrap();
            old_pocket.advance_counter_to(info.id, 42).await.unwrap();
            old_mintmelt
                .store_melt("existing-quote".to_owned(), None)
                .await
                .unwrap();
            old_pocket.store_new(proof.clone()).await.unwrap()
        };

        let before = migration_ids(db.as_ref());

        // new creation
        build_wallet_dbs(1, wallet_id, &unit, db.clone(), seed)
            .await
            .unwrap();
        let (reopened, reopened_mm) = build_pocket_dbs(wallet_id, &unit, db.clone(), seed).unwrap();
        assert_eq!(reopened.list_unspent().await.unwrap().get(&y), Some(&proof),);
        assert_eq!(reopened.reserve_counter(info.id, 0).await.unwrap(), 42,);
        assert_eq!(
            reopened_mm.list_melts().await.unwrap(),
            vec!["existing-quote".to_owned()],
        );
        assert_eq!(migration_ids(db.as_ref()), before);
    }
}
