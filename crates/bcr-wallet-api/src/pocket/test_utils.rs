pub mod tests {
    use crate::Result;
    use crate::external::mint::ClowderMintConnector;
    use crate::pocket::{
        PocketApi,
        unit::{MeltProtestResult, ProtestResult, UnitPocketApi},
    };
    use crate::types::{MeltSummary, MintSummary, SendSummary};
    use crate::wallet::types::SwapConfig;
    use async_trait::async_trait;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;
    use uuid::Uuid;

    use bcr_common::cashu::{self, Amount, CurrencyUnit};
    use bcr_common::ecash::{self, KeySetInfo, MintKeySetInfo};
    use bitcoin::secp256k1;

    pub fn test_kinfos(info: MintKeySetInfo) -> HashMap<ecash::Id, KeySetInfo> {
        let mut map = HashMap::new();
        map.insert(info.id, KeySetInfo::from(info));
        map
    }

    pub fn generate_wide_ecash_keyset() -> (MintKeySetInfo, ecash::MintKeySet) {
        let (mut info, _) = bcr_common::core_tests::generate_random_ecash_keyset();
        let amounts: Vec<u64> = (0..64).map(|i| 1u64 << i).collect();
        let set = cashu::MintKeySet::generate_from_seed(
            secp256k1::SECP256K1,
            &[7; 32],
            &amounts,
            CurrencyUnit::Sat,
            info.derivation_path.clone(),
            0,
            None,
            cashu::nut02::KeySetVersion::Version01,
        );
        info.id = set.id.into();
        info.amounts = amounts;
        (info, set.try_into().expect("sat keyset"))
    }

    pub fn test_swap_config() -> SwapConfig {
        let keypair = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        SwapConfig {
            expiry: time::Duration::seconds(600),
            alpha_pk: secp256k1::PublicKey::from_keypair(&keypair),
            transaction: None,
        }
    }

    pub fn mock_commitment_result() -> crate::external::mint::SwapCommitmentResult {
        let ephemeral = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let key = cashu::SecretKey::generate();
        crate::external::mint::SwapCommitmentResult {
            inputs_ys: vec![],
            outputs: vec![],
            expiry: 1000,
            commitment: key.sign(&[0u8; 32]).unwrap(),
            ephemeral_secret: secp256k1::SecretKey::from_keypair(&ephemeral),
            body_content: "test".to_string(),
            wallet_key: cashu::PublicKey::from(secp256k1::PublicKey::from_keypair(&ephemeral)),
        }
    }

    pub fn mock_attestation() -> bcr_common::wire::attestation::IssuanceAttestation {
        let keypair = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let msg = secp256k1::Message::from_digest([7u8; 32]);
        let signature = secp256k1::global::SECP256K1.sign_schnorr(&msg, &keypair);
        bcr_common::wire::attestation::IssuanceAttestation {
            beta_id: keypair.public_key(),
            fp_digest: [1u8; 32],
            coords_mac: [2u8; 32],
            signature,
        }
    }

    pub fn setup_commitment_mocks(
        connector: &mut crate::external::mint::MockClowderMintConnector,
        db: &mut bcr_wallet_persistence::MockPocketRepository,
    ) {
        db.expect_list_commitments().returning(|| Ok(vec![]));
        connector
            .expect_post_swap_commitment()
            .times(1)
            .returning(|_, _, _, _, _| Ok(mock_commitment_result()));
        db.expect_mark_reservations_sent().returning(|_| Ok(()));
        db.expect_clear_reservations().returning(|_| Ok(()));
        db.expect_store_commitment().times(1).returning(|_| Ok(()));
        db.expect_delete_commitment().times(1).returning(|_| Ok(()));
    }

    pub fn valid_attestation_for(
        req: &bcr_common::wire::attestation::IssuanceAttestationRequest,
    ) -> bcr_common::wire::attestation::IssuanceAttestation {
        use bcr_common::wire::attestation as wire_attestation;
        let keypair = secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng());
        let fp_digest = wire_attestation::fp_digest(&req.inputs);
        let coords_mac = [2u8; 32];
        let msg_hash = wire_attestation::attest_message(&req.alpha_id, &fp_digest, &coords_mac);
        let msg = secp256k1::Message::from_digest(*msg_hash.as_ref());
        let signature = secp256k1::global::SECP256K1.sign_schnorr(&msg, &keypair);
        wire_attestation::IssuanceAttestation {
            beta_id: keypair.public_key(),
            fp_digest,
            coords_mac,
            signature,
        }
    }

    pub fn setup_attestation_mock(connector: &mut crate::external::mint::MockClowderMintConnector) {
        connector
            .expect_post_attest_issuance()
            .returning(|req| Ok(valid_attestation_for(&req)));
    }

    pub fn test_beta_provider() -> crate::pocket::RandomBetaProvider {
        let mut beta_mock = crate::external::mint::MockClowderMintConnector::new();
        setup_attestation_mock(&mut beta_mock);
        let alpha_id = bitcoin::secp256k1::PublicKey::from_keypair(
            &bitcoin::secp256k1::Keypair::new_global(&mut secp256k1::rand::thread_rng()),
        );
        crate::pocket::RandomBetaProvider::new(
            vec![Arc::new(beta_mock) as Arc<dyn crate::ClowderMintConnector>],
            alpha_id,
        )
        .unwrap()
    }

    mockall::mock! {
        pub UnitPocket {}

        #[async_trait]
        impl PocketApi for UnitPocket {
            async fn balance(&self,
                keysets_info: &HashMap<ecash::Id, KeySetInfo>,
            ) -> Result<crate::pocket::PocketBalance>;
            async fn receive_proofs(
                &self,
                client: Arc<dyn ClowderMintConnector>,
                keysets_info: &HashMap<ecash::Id, KeySetInfo>,
                proofs: Vec<cashu::Proof>,
                swap_config: SwapConfig,
            ) -> Result<(Amount, Vec<cashu::PublicKey>, Option<bitcoin::secp256k1::schnorr::Signature>)>;
            async fn prepare_send(&self, amount: Amount,
                keysets_info: &HashMap<ecash::Id, KeySetInfo>,
            ) -> Result<SendSummary>;
            async fn send_proofs(
                &self,
                rid: Uuid,
                keysets_info: &HashMap<ecash::Id, KeySetInfo>,
                client: Arc<dyn ClowderMintConnector>,
                swap_config: SwapConfig,
            ) -> Result<(HashMap<cashu::PublicKey, cashu::Proof>, crate::pocket::Reservation)>;
            async fn restore_local_proofs(
                &self,
                keysets_info: &HashMap<ecash::Id, KeySetInfo>,
                client: Arc<dyn ClowderMintConnector>,
            ) -> Result<crate::pocket::RestoreSummary>;
            async fn retain_migratable_proofs(&self, substitute: &std::collections::HashSet<ecash::Id>) -> Result<Vec<cashu::PublicKey>>;
            async fn return_proofs_to_send_for_offline_payment(
                &self,
                rid: Uuid,
            ) -> Result<(Amount, HashMap<cashu::PublicKey, cashu::Proof>, crate::pocket::Reservation)>;
            async fn swap_to_unlocked_substitute_proofs(
                &self,
                proofs: Vec<cashu::Proof>,
                keysets_info: &HashMap<ecash::Id, KeySetInfo>,
                keysets: HashMap<ecash::Id, bcr_common::ecash::KeySet>,
                substitute_client: Arc<dyn ClowderMintConnector>,
                substitute_clowder_id: secp256k1::PublicKey,
                beta_provider: crate::pocket::RandomBetaProvider,
                send_amount: Amount,
                swap_config: SwapConfig,
            ) -> Result<Vec<cashu::Proof>>;
            async fn dev_mode_detailed_balance(
                &self,
                keysets_info: &HashMap<ecash::Id, KeySetInfo>,
            ) -> Result<HashMap<ecash::Id, (Option<u64>, Amount)>>;
            async fn delete(&self) -> Result<()>;
        }

        #[async_trait]
        impl UnitPocketApi for UnitPocket {
            async fn reclaim_proofs(
                &self,
                ys: &[cashu::PublicKey],
                keysets_info: &HashMap<ecash::Id, KeySetInfo>,
                client: Arc<dyn ClowderMintConnector>,
                swap_config: SwapConfig,
            ) -> Result<Amount>;
            async fn recover_pending_stale_proofs(
                &self,
                pending_txs_ys: &[cashu::PublicKey],
                keysets_info: &HashMap<ecash::Id, KeySetInfo>,
                client: Arc<dyn ClowderMintConnector>,
                swap_config: SwapConfig,
            ) -> Result<Amount>;
            async fn clean_up_spent_proofs(&self, client: Arc<dyn ClowderMintConnector>) -> Result<usize>;
            async fn fetch_foreign_mint_proofs(&self) -> Result<Vec<bcr_wallet_core::types::ForeignMintProof>>;
            async fn delete_foreign_mint_proofs(&self, clowder_id: secp256k1::PublicKey, ys: Vec<cashu::PublicKey>);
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
            ) -> Result<(bitcoin::Txid, Uuid, HashMap<cashu::PublicKey, cashu::Proof>, crate::pocket::Reservation)>;
            async fn mint_onchain(
                &self,
                amount: bitcoin::Amount,
                keysets_info: &HashMap<ecash::Id, KeySetInfo>,
                client: Arc<dyn ClowderMintConnector>,
            ) -> Result<MintSummary>;
            async fn check_pending_mints(
                &self,
                client: Arc<dyn ClowderMintConnector>,
            ) -> Result<BTreeMap<Uuid, crate::pocket::unit::CheckPendingMintResult>>;
            async fn reclaim_mint(
                &self,
                qid: Uuid,
                keysets_info: &HashMap<ecash::Id, KeySetInfo>,
                client: Arc<dyn ClowderMintConnector>,
            ) -> Result<crate::pocket::unit::CheckPendingMintResult>;
            async fn finish_reclaims(
                &self,
                client: Arc<dyn ClowderMintConnector>,
            ) -> Result<Vec<(Uuid, crate::pocket::unit::CheckPendingMintResult)>>;
            async fn mint_quotes(&self) -> Result<Vec<bcr_wallet_core::types::MintQuote>>;
            async fn check_pending_commitments(
                &self,
                tstamp: u64,
                client: Arc<dyn ClowderMintConnector>,
            ) -> Result<Vec<(bcr_wallet_core::types::Transaction, bitcoin::secp256k1::schnorr::Signature)>>;
            async fn protest_mint(
                &self,
                qid: Uuid,
                client: Arc<dyn ClowderMintConnector>,
            ) -> Result<ProtestResult>;
            async fn has_commitment(
                &self,
                commitment_sig: bitcoin::secp256k1::schnorr::Signature,
            ) -> Result<bool>;
            async fn protest_swap(
                &self,
                commitment_sig: bitcoin::secp256k1::schnorr::Signature,
                alpha_client: Arc<dyn ClowderMintConnector>,
            ) -> Result<ProtestResult>;
            async fn protest_melt(
                &self,
                quote_id: Uuid,
            ) -> Result<MeltProtestResult>;
            async fn list_melt_commitments(&self) -> Result<Vec<(Uuid, u64)>>;
            async fn lock_exchange(
                &self,
                record: bcr_wallet_persistence::ExchangeRecord,
                keysets: HashMap<ecash::Id, bcr_common::ecash::KeySet>,
                alpha_client: Arc<dyn ClowderMintConnector>,
                swap_config: SwapConfig,
                alpha_beta: Arc<dyn crate::pocket::BetaProvider>,
            ) -> Result<Vec<cashu::Proof>>;
            async fn delete_exchange_record(&self, hash_lock: bitcoin::hashes::sha256::Hash) -> Result<()>;
            async fn delete_swap_commitment(&self, commitment: bitcoin::secp256k1::schnorr::Signature);
            fn exchange_key(&self, proofs: &[cashu::Proof]) -> Result<cashu::SecretKey>;
            async fn refund_expired_exchanges(
                &self,
                tstamp: u64,
                client_factory: &crate::external::mint::ClientFactory,
            ) -> Result<usize>;
            fn with_beta_provider(
                &self,
                beta: Arc<dyn crate::pocket::BetaProvider>,
            ) -> Box<dyn UnitPocketApi>;
        }
    }
}
