use crate::{ClowderMintConnector, error::Result};
use bcr_common::{
    cashu::{self, nut00 as cdk00, nut01 as cdk01, nut07 as cdk07, nut09 as cdk09},
    core::signature::{ECashSignatureError, ECashSignatureResult, unblind_ecash_signature},
    ecash,
};
use bcr_wallet_core::types::Seed;
use bcr_wallet_persistence::PocketRepository;
use std::{collections::HashMap, ops::AddAssign, sync::Arc};

// as recommended by NUT13
const EMPTY_RESPONSES_BEFORE_ABORT: usize = 3;
const EMPTY_RESPONSES_BEFORE_ABORT_MINTABLE: usize = 64;
const BATCH_SIZE: u32 = 100;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RestoreSummary {
    pub restored: usize,
    pub rejected: usize,
}

impl RestoreSummary {
    pub fn signed(&self) -> usize {
        self.restored + self.rejected
    }
}

impl AddAssign for RestoreSummary {
    fn add_assign(&mut self, other: Self) {
        self.restored += other.restored;
        self.rejected += other.rejected;
    }
}

pub async fn restore_keysetid(
    seed: &Seed,
    kid: ecash::Id,
    mintable: bool,
    client: &Arc<dyn ClowderMintConnector>,
    db: &dyn PocketRepository,
) -> Result<RestoreSummary> {
    let max_empty = if mintable {
        EMPTY_RESPONSES_BEFORE_ABORT_MINTABLE
    } else {
        EMPTY_RESPONSES_BEFORE_ABORT
    };
    let mut zero_response_counter = 0;
    let mut total = RestoreSummary::default();
    let mut cursor = 0; // always start at 0 for restore
    while zero_response_counter < max_empty {
        let batch = restore_batch(seed, kid, client, db, cursor, BATCH_SIZE).await?;
        cursor += BATCH_SIZE;
        if batch.signed() == 0 {
            zero_response_counter += 1;
        } else {
            zero_response_counter = 0;
            db.advance_counter_to(kid, cursor).await?;
        }
        total += batch;
    }
    Ok(total)
}

pub(super) fn unblind_verified(
    keyset: &ecash::KeySet,
    premint: &cdk00::PreMint,
    signature: cashu::BlindSignature,
) -> ECashSignatureResult<cdk00::Proof> {
    let key = keyset
        .keys
        .get(&signature.amount.to_u64())
        .ok_or(ECashSignatureError::NoKeyForAmount(signature.amount))?;
    signature.verify_dleq(
        cashu::PublicKey::from(*key),
        premint.blinded_message.blinded_secret,
    )?;
    unblind_ecash_signature(keyset, premint.clone(), signature)
}

async fn restore_batch(
    seed: &Seed,
    kid: ecash::Id,
    client: &Arc<dyn ClowderMintConnector>,
    db: &dyn PocketRepository,
    counter: u32,
    batch_size: u32,
) -> Result<RestoreSummary> {
    let mut summary = RestoreSummary::default();
    let premints =
        cdk00::PreMintSecrets::restore_batch(kid.into(), seed, counter, counter + batch_size)?;
    let request = cdk09::RestoreRequest {
        outputs: premints.blinded_messages(),
    };
    let resp = client.post_restore(request).await?;
    if resp.is_empty() {
        return Ok(summary);
    }
    let keyset = client.get_mint_keyset(kid).await?;
    let mut proofs: HashMap<cdk01::PublicKey, cdk00::Proof> = HashMap::new();
    let mut requested: HashMap<cdk00::BlindedMessage, &cdk00::PreMint> = premints
        .secrets
        .iter()
        .map(|premint| (premint.blinded_message.clone(), premint))
        .collect();
    for (output, signature) in resp.into_iter() {
        let Some(premint) = requested.remove(&output) else {
            tracing::warn!("skipped unexpected restored output: kid: {kid}");
            continue;
        };
        match unblind_verified(&keyset, premint, signature) {
            Ok(proof) => {
                proofs.insert(proof.y()?, proof);
            }
            Err(e) => {
                tracing::warn!("rejected restored signature: kid: {kid}, error: {e}");
                summary.rejected += 1;
            }
        }
    }
    if proofs.is_empty() {
        return Ok(summary);
    }
    let request = cdk07::CheckStateRequest {
        ys: proofs.keys().cloned().collect(),
    };
    let states = client.post_check_state(request).await?;
    let mut restored = Vec::with_capacity(proofs.len());
    for state in states {
        match proofs.remove(&state.y) {
            Some(proof) => restored.push((state.state, proof)),
            None => {
                tracing::warn!("skipped unexpected check state: kid: {kid}, y: {}", state.y);
                summary.rejected += 1;
            }
        }
    }
    for (y, proof) in proofs {
        tracing::warn!("missing check state, stored as pending: kid: {kid}, y: {y}");
        restored.push((cdk07::State::Pending, proof));
    }
    let restored_len = restored.len();
    for (state, proof) in restored {
        match state {
            cdk07::State::Unspent => {
                db.store_new(proof).await?;
            }
            cdk07::State::Pending | cdk07::State::PendingSpent => {
                db.store_pendingspent(proof).await?;
            }
            _ => {}
        }
    }
    summary.restored = restored_len;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external::mint::MockClowderMintConnector;
    use bcr_common::{core::signature, core_tests};
    use bcr_wallet_persistence::{MockPocketRepository, test_utils::tests::zero_seed};
    use cashu::{Amount, nut07 as cdk07};
    use mockall::predicate::eq;
    use rand::RngExt;

    fn restored(restored: usize) -> RestoreSummary {
        RestoreSummary {
            restored,
            rejected: 0,
        }
    }

    fn sign_restored_output(
        keyset: &ecash::MintKeySet,
        blind: &cdk00::BlindedMessage,
    ) -> cashu::BlindSignature {
        let signable = cdk00::BlindedMessage {
            amount: Amount::from(1),
            ..blind.clone()
        };
        signature::sign_ecash(keyset, &signable).expect("signature should be generated")
    }

    #[tokio::test]
    async fn restore_batch_empty_response() {
        let seed = zero_seed();
        let (_, keyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&keyset, None);
        let mut client = MockClowderMintConnector::new();
        let db = MockPocketRepository::new();
        client
            .expect_post_restore()
            .times(1)
            .returning(|_| Ok(vec![]));

        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        super::restore_batch(&seed, keyset.id, &arc_client, &db, 0, BATCH_SIZE)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn restore_batch_all_spent() {
        let seed = zero_seed();
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let mut client = MockClowderMintConnector::new();
        let db = MockPocketRepository::new();
        let cloned = mintkeyset.clone();
        client
            .expect_post_restore()
            .times(1)
            .returning(move |request| {
                let mut rng = rand::rng();
                let signatures = request
                    .outputs
                    .iter()
                    .map(|blind| {
                        let mut bblind = blind.clone();
                        let num = rng.random_range(..10);
                        bblind.amount = Amount::from(2u64.pow(num));
                        signature::sign_ecash(&cloned, &bblind)
                            .expect("signatures should be generated")
                    })
                    .collect::<Vec<_>>();
                Ok(request
                    .outputs
                    .into_iter()
                    .zip(signatures)
                    .collect::<Vec<_>>())
            });
        client
            .expect_get_mint_keyset()
            .times(1)
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&mintkeyset, None)));
        client
            .expect_post_check_state()
            .times(1)
            .returning(move |request| {
                let states = request
                    .ys
                    .iter()
                    .map(|y| cdk07::ProofState {
                        y: *y,
                        state: cdk07::State::Spent,
                        witness: None,
                    })
                    .collect();
                Ok(states)
            });

        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        super::restore_batch(&seed, keyset.id, &arc_client, &db, 0, BATCH_SIZE)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn restore_batch_all_unspent() {
        let seed = zero_seed();
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let mut client = MockClowderMintConnector::new();
        let mut db = MockPocketRepository::new();
        let cloned_mintkeyset = mintkeyset.clone();
        client
            .expect_post_restore()
            .times(1)
            .returning(move |request| {
                let mut rng = rand::rng();
                let signatures = request
                    .outputs
                    .iter()
                    .map(|blind| {
                        let mut bblind = blind.clone();
                        let num = rng.random_range(..10);
                        bblind.amount = Amount::from(2u64.pow(num));
                        signature::sign_ecash(&cloned_mintkeyset, &bblind)
                            .expect("signatures should be generated")
                    })
                    .collect::<Vec<_>>();
                Ok(request
                    .outputs
                    .into_iter()
                    .zip(signatures)
                    .collect::<Vec<_>>())
            });
        client
            .expect_get_mint_keyset()
            .times(1)
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&mintkeyset, None)));
        client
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
        db.expect_store_new()
            .times(BATCH_SIZE as usize)
            .returning(|p| Ok(p.y().expect("proof should have y")));

        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        let restored_proofs =
            super::restore_batch(&seed, keyset.id, &arc_client, &db, 0, BATCH_SIZE)
                .await
                .unwrap();
        assert_eq!(restored_proofs, restored(BATCH_SIZE as usize));
    }

    #[tokio::test]
    async fn restore_batch_all_pending() {
        let seed = zero_seed();
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let mut client = MockClowderMintConnector::new();
        let mut db = MockPocketRepository::new();
        let cloned_mintkeyset = mintkeyset.clone();
        client
            .expect_post_restore()
            .times(1)
            .returning(move |request| {
                let mut rng = rand::rng();
                let signatures = request
                    .outputs
                    .iter()
                    .map(|blind| {
                        let mut bblind = blind.clone();
                        let num = rng.random_range(..10);
                        bblind.amount = Amount::from(2u64.pow(num));
                        signature::sign_ecash(&cloned_mintkeyset, &bblind)
                            .expect("signatures should be generated")
                    })
                    .collect::<Vec<_>>();
                Ok(request
                    .outputs
                    .into_iter()
                    .zip(signatures)
                    .collect::<Vec<_>>())
            });
        client
            .expect_get_mint_keyset()
            .times(1)
            .returning(move |_| Ok(bcr_wallet_core::util::to_keyset(&mintkeyset, None)));
        client
            .expect_post_check_state()
            .times(1)
            .returning(move |request| {
                let states = request
                    .ys
                    .iter()
                    .map(|y| cdk07::ProofState {
                        y: *y,
                        state: cdk07::State::PendingSpent,
                        witness: None,
                    })
                    .collect();
                Ok(states)
            });
        db.expect_store_pendingspent()
            .times(BATCH_SIZE as usize)
            .returning(|p| Ok(p.y().expect("proof should have y")));

        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        let restored_proofs =
            super::restore_batch(&seed, keyset.id, &arc_client, &db, 0, BATCH_SIZE)
                .await
                .unwrap();
        assert_eq!(restored_proofs, restored(BATCH_SIZE as usize));
    }

    #[tokio::test]
    async fn restore_keysetid_1stbatch() {
        let seed = zero_seed();
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let mut client = MockClowderMintConnector::new();
        client
            .expect_get_mint_keyset()
            .times(1)
            .returning(move |_| Ok(keyset.clone()));
        let mut db = MockPocketRepository::new();
        let cloned_mintkeyset = mintkeyset.clone();
        client
            .expect_post_restore()
            .times(1)
            .returning(move |request| {
                let cdk09::RestoreRequest { outputs } = request;
                let signatures = outputs
                    .iter()
                    .map(|blind| {
                        let mut bblind = blind.clone();
                        bblind.amount = Amount::from(1u64);
                        signature::sign_ecash(&cloned_mintkeyset, &bblind)
                            .expect("signatures should be generated")
                    })
                    .collect::<Vec<_>>();
                Ok(outputs.into_iter().zip(signatures).collect::<Vec<_>>())
            });
        client
            .expect_post_check_state()
            .times(1)
            .returning(move |request| {
                let states: Vec<cdk07::ProofState> = request
                    .ys
                    .iter()
                    .map(|y| cdk07::ProofState {
                        state: cdk07::State::Unspent,
                        y: *y,
                        witness: None,
                    })
                    .collect();
                Ok(states)
            });
        db.expect_store_new()
            .times(BATCH_SIZE as usize)
            .returning(|p| Ok(p.y().unwrap()));
        db.expect_advance_counter_to()
            .times(1)
            .with(eq(mintkeyset.id), eq(BATCH_SIZE))
            .returning(|_, _| Ok(()));
        client
            .expect_post_restore()
            .times(EMPTY_RESPONSES_BEFORE_ABORT)
            .returning(move |_| Ok(vec![]));
        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        let total_restored = restore_keysetid(&seed, mintkeyset.id, false, &arc_client, &db)
            .await
            .unwrap();
        assert_eq!(total_restored, restored(BATCH_SIZE as usize));
    }

    #[tokio::test]
    async fn restore_keysetid_reaches_a_paid_quote_behind_many_unpaid_ones() {
        const UNPAID_BATCHES: usize = 40;
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let kid = mintkeyset.id;
        let mut client = MockClowderMintConnector::new();
        client
            .expect_get_mint_keyset()
            .returning(move |_| Ok(keyset.clone()));
        client
            .expect_post_restore()
            .times(UNPAID_BATCHES)
            .returning(|_| Ok(vec![]));
        client
            .expect_post_restore()
            .times(1)
            .returning(move |request| {
                let output = request.outputs[0].clone();
                let signature = sign_restored_output(&mintkeyset, &output);
                Ok(vec![(output, signature)])
            });
        client.expect_post_restore().returning(|_| Ok(vec![]));
        client.expect_post_check_state().returning(|request| {
            Ok(request
                .ys
                .iter()
                .map(|y| cdk07::ProofState {
                    state: cdk07::State::Unspent,
                    y: *y,
                    witness: None,
                })
                .collect())
        });
        let mut db = MockPocketRepository::new();
        db.expect_store_new()
            .times(1)
            .returning(|p| Ok(p.y().unwrap()));
        db.expect_advance_counter_to().returning(|_, _| Ok(()));

        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        let total = restore_keysetid(&zero_seed(), kid, true, &arc_client, &db)
            .await
            .unwrap();
        assert_eq!(total, restored(1));
    }

    #[tokio::test]
    async fn restore_keysetid_2ndbatch() {
        let seed = zero_seed();
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let mut client = MockClowderMintConnector::new();
        client
            .expect_get_mint_keyset()
            .times(1)
            .returning(move |_| Ok(keyset.clone()));
        let mut db = MockPocketRepository::new();
        client
            .expect_post_restore()
            .times(1)
            .returning(move |_| Ok(vec![]));
        let cloned_mintkeyset = mintkeyset.clone();
        client
            .expect_post_restore()
            .times(1)
            .returning(move |request| {
                let cdk09::RestoreRequest { outputs } = request;
                let signatures = outputs
                    .iter()
                    .map(|blind| {
                        let mut bblind = blind.clone();
                        bblind.amount = Amount::from(1u64);
                        signature::sign_ecash(&cloned_mintkeyset, &bblind)
                            .expect("signatures should be generated")
                    })
                    .collect::<Vec<_>>();
                Ok(outputs.into_iter().zip(signatures).collect::<Vec<_>>())
            });
        client
            .expect_post_check_state()
            .times(1)
            .returning(move |request| {
                let states: Vec<cdk07::ProofState> = request
                    .ys
                    .iter()
                    .map(|y| cdk07::ProofState {
                        state: cdk07::State::Unspent,
                        y: *y,
                        witness: None,
                    })
                    .collect();
                Ok(states)
            });
        db.expect_store_new()
            .times(BATCH_SIZE as usize)
            .returning(|p| Ok(p.y().unwrap()));
        db.expect_advance_counter_to()
            .times(1)
            .with(eq(mintkeyset.id), eq(2 * BATCH_SIZE))
            .returning(|_, _| Ok(()));
        client
            .expect_post_restore()
            .times(EMPTY_RESPONSES_BEFORE_ABORT)
            .returning(move |_| Ok(vec![]));
        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        let total_restored = restore_keysetid(&seed, mintkeyset.id, false, &arc_client, &db)
            .await
            .unwrap();
        assert_eq!(total_restored, restored(BATCH_SIZE as usize));
    }

    #[tokio::test]
    async fn restore_keysetid_2ndpartial() {
        let seed = zero_seed();
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let mut client = MockClowderMintConnector::new();
        client
            .expect_get_mint_keyset()
            .times(1)
            .returning(move |_| Ok(keyset.clone()));
        let mut db = MockPocketRepository::new();
        client
            .expect_post_restore()
            .times(1)
            .returning(move |_| Ok(vec![]));
        let cloned_mintkeyset = mintkeyset.clone();
        client
            .expect_post_restore()
            .times(1)
            .returning(move |request| {
                let cdk09::RestoreRequest { mut outputs } = request;
                outputs.truncate(outputs.len() / 3);
                let signatures = outputs
                    .iter()
                    .map(|blind| {
                        let mut bblind = blind.clone();
                        bblind.amount = Amount::from(1u64);
                        signature::sign_ecash(&cloned_mintkeyset, &bblind)
                            .expect("signatures should be generated")
                    })
                    .collect::<Vec<_>>();
                Ok(outputs.into_iter().zip(signatures).collect::<Vec<_>>())
            });
        client
            .expect_post_check_state()
            .times(1)
            .returning(move |request| {
                let states: Vec<cdk07::ProofState> = request
                    .ys
                    .iter()
                    .map(|y| cdk07::ProofState {
                        state: cdk07::State::Unspent,
                        y: *y,
                        witness: None,
                    })
                    .collect();
                Ok(states)
            });
        db.expect_store_new()
            .times((BATCH_SIZE / 3) as usize)
            .returning(|p| Ok(p.y().unwrap()));
        db.expect_advance_counter_to()
            .times(1)
            .with(eq(mintkeyset.id), eq(2 * BATCH_SIZE))
            .returning(|_, _| Ok(()));
        client
            .expect_post_restore()
            .times(EMPTY_RESPONSES_BEFORE_ABORT)
            .returning(move |_| Ok(vec![]));
        //
        let arc_client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        let total_restored = restore_keysetid(&seed, mintkeyset.id, false, &arc_client, &db)
            .await
            .unwrap();
        assert_eq!(total_restored, restored((BATCH_SIZE / 3) as usize));
    }

    type Restored = Vec<(cdk00::BlindedMessage, cashu::BlindSignature)>;

    fn mock_restore(
        respond: impl Fn(&ecash::MintKeySet, Vec<cdk00::BlindedMessage>) -> Restored + Send + 'static,
    ) -> (ecash::Id, MockClowderMintConnector) {
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = mintkeyset.id;
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let mut client = MockClowderMintConnector::new();
        client
            .expect_post_restore()
            .times(1)
            .returning(move |request| Ok(respond(&mintkeyset, request.outputs)));
        client
            .expect_get_mint_keyset()
            .times(1)
            .returning(move |_| Ok(keyset.clone()));
        (kid, client)
    }

    fn sign_all(keyset: &ecash::MintKeySet, outputs: Vec<cdk00::BlindedMessage>) -> Restored {
        outputs
            .into_iter()
            .map(|blind| {
                let signature = sign_restored_output(keyset, &blind);
                (blind, signature)
            })
            .collect()
    }

    fn mock_check_state(
        client: &mut MockClowderMintConnector,
        respond: impl Fn(Vec<cdk01::PublicKey>) -> Vec<cdk07::ProofState> + Send + 'static,
    ) {
        client
            .expect_post_check_state()
            .times(1)
            .returning(move |request| Ok(respond(request.ys)));
    }

    fn proof_state(y: cdk01::PublicKey, state: cdk07::State) -> cdk07::ProofState {
        cdk07::ProofState {
            y,
            state,
            witness: None,
        }
    }

    async fn run_restore_batch(
        kid: ecash::Id,
        client: MockClowderMintConnector,
        db: &MockPocketRepository,
    ) -> Result<RestoreSummary> {
        let client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        super::restore_batch(&zero_seed(), kid, &client, db, 0, BATCH_SIZE).await
    }

    fn unrequested_output(keyset: &ecash::MintKeySet) -> Restored {
        let other =
            cdk00::PreMintSecrets::restore_batch(keyset.id.into(), &zero_seed(), 1000, 1001)
                .expect("premints should be generated");
        sign_all(keyset, other.blinded_messages())
    }

    async fn restore_batch_summary(
        respond: impl Fn(&ecash::MintKeySet, Vec<cdk00::BlindedMessage>) -> Restored + Send + 'static,
        check_state: impl Fn(Vec<cdk01::PublicKey>) -> Vec<cdk07::ProofState> + Send + 'static,
        stored: usize,
    ) -> RestoreSummary {
        let (kid, mut client) = mock_restore(respond);
        mock_check_state(&mut client, check_state);
        let mut db = MockPocketRepository::new();
        db.expect_store_new()
            .times(stored)
            .returning(|p| Ok(p.y().expect("proof should have y")));
        run_restore_batch(kid, client, &db).await.unwrap()
    }

    fn all_unspent(ys: Vec<cdk01::PublicKey>) -> Vec<cdk07::ProofState> {
        ys.into_iter()
            .map(|y| proof_state(y, cdk07::State::Unspent))
            .collect()
    }

    fn summary(restored: usize, rejected: usize) -> RestoreSummary {
        RestoreSummary { restored, rejected }
    }

    #[tokio::test]
    async fn restore_batch_unrequested_output_skips_only_that_output() {
        let result = restore_batch_summary(
            |keyset, outputs| {
                let mut restored = sign_all(keyset, outputs);
                restored.splice(1..1, unrequested_output(keyset));
                restored
            },
            all_unspent,
            BATCH_SIZE as usize,
        )
        .await;
        assert_eq!(result, summary(BATCH_SIZE as usize, 0));
    }

    #[tokio::test]
    async fn restore_batch_rotated_response_restores_every_output() {
        let result = restore_batch_summary(
            |keyset, mut outputs| {
                outputs.rotate_right(1);
                sign_all(keyset, outputs)
            },
            all_unspent,
            BATCH_SIZE as usize,
        )
        .await;
        assert_eq!(result, summary(BATCH_SIZE as usize, 0));
    }

    #[tokio::test]
    async fn restore_batch_duplicate_output_skips_only_the_duplicate() {
        let result = restore_batch_summary(
            |keyset, mut outputs| {
                outputs.insert(1, outputs[0].clone());
                sign_all(keyset, outputs)
            },
            all_unspent,
            BATCH_SIZE as usize,
        )
        .await;
        assert_eq!(result, summary(BATCH_SIZE as usize, 0));
    }

    async fn restore_batch_rejecting_first(
        tamper: impl Fn(&mut cashu::BlindSignature) + Send + 'static,
    ) -> RestoreSummary {
        let (kid, mut client) = mock_restore(move |keyset, outputs| {
            let mut restored = sign_all(keyset, outputs);
            tamper(&mut restored[0].1);
            restored
        });
        mock_check_state(&mut client, |ys| {
            assert_eq!(ys.len(), BATCH_SIZE as usize - 1);
            ys.into_iter()
                .map(|y| proof_state(y, cdk07::State::Unspent))
                .collect()
        });
        let mut db = MockPocketRepository::new();
        db.expect_store_new()
            .times(BATCH_SIZE as usize - 1)
            .returning(|p| Ok(p.y().expect("proof should have y")));
        run_restore_batch(kid, client, &db).await.unwrap()
    }

    const REJECTED_FIRST: RestoreSummary = RestoreSummary {
        restored: BATCH_SIZE as usize - 1,
        rejected: 1,
    };

    #[tokio::test]
    async fn restore_batch_missing_dleq_rejects_only_that_proof() {
        let summary = restore_batch_rejecting_first(|signature| signature.dleq = None).await;
        assert_eq!(summary, REJECTED_FIRST);
    }

    #[tokio::test]
    async fn restore_batch_invalid_dleq_rejects_only_that_proof() {
        let summary = restore_batch_rejecting_first(|signature| {
            let dleq = signature.dleq.as_mut().expect("dleq should be present");
            std::mem::swap(&mut dleq.e, &mut dleq.s);
        })
        .await;
        assert_eq!(summary, REJECTED_FIRST);
    }

    #[tokio::test]
    async fn restore_batch_unknown_keyset_amount_rejects_only_that_proof() {
        let summary =
            restore_batch_rejecting_first(|signature| signature.amount = Amount::from(3u64)).await;
        assert_eq!(summary, REJECTED_FIRST);
    }

    #[tokio::test]
    async fn restore_batch_wrong_keyset_id_rejects_only_that_proof() {
        let (_, other_keyset) = core_tests::generate_random_ecash_keyset();
        let other_id: cashu::nut02::Id = other_keyset.id.into();
        let summary =
            restore_batch_rejecting_first(move |signature| signature.keyset_id = other_id).await;
        assert_eq!(summary, REJECTED_FIRST);
    }

    #[tokio::test]
    async fn restore_keysetid_all_rejected_advances_counter() {
        let (kid, mut client) = mock_restore(|keyset, outputs| {
            let mut restored = sign_all(keyset, outputs);
            restored
                .iter_mut()
                .for_each(|(_, signature)| signature.dleq = None);
            restored
        });
        client
            .expect_post_restore()
            .times(EMPTY_RESPONSES_BEFORE_ABORT)
            .returning(|_| Ok(vec![]));
        let mut db = MockPocketRepository::new();
        db.expect_advance_counter_to()
            .times(1)
            .with(eq(kid), eq(BATCH_SIZE))
            .returning(|_, _| Ok(()));

        let client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        let summary = restore_keysetid(&zero_seed(), kid, false, &client, &db)
            .await
            .unwrap();
        assert_eq!(
            summary,
            RestoreSummary {
                restored: 0,
                rejected: BATCH_SIZE as usize,
            }
        );
    }

    #[tokio::test]
    async fn restore_finds_funds_behind_unpaid_mint_quotes() {
        const UNPAID_QUOTES: usize = 20;
        let (_, mintkeyset) = core_tests::generate_random_ecash_keyset();
        let kid = mintkeyset.id;
        let denominations = mintkeyset.keys.len();
        let gap = (UNPAID_QUOTES * denominations).div_ceil(BATCH_SIZE as usize);
        let keyset = bcr_wallet_core::util::to_keyset(&mintkeyset, None);
        let mut client = MockClowderMintConnector::new();
        client
            .expect_get_mint_keyset()
            .returning(move |_| Ok(keyset.clone()));
        client
            .expect_post_restore()
            .times(gap)
            .returning(|_| Ok(vec![]));
        client
            .expect_post_restore()
            .times(1)
            .returning(move |request| Ok(sign_all(&mintkeyset, request.outputs)));
        client
            .expect_post_restore()
            .times(EMPTY_RESPONSES_BEFORE_ABORT_MINTABLE)
            .returning(|_| Ok(vec![]));
        mock_check_state(&mut client, all_unspent);
        let mut db = MockPocketRepository::new();
        db.expect_store_new().returning(|p| Ok(p.y().unwrap()));
        db.expect_advance_counter_to().returning(|_, _| Ok(()));

        let client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        let summary = restore_keysetid(&zero_seed(), kid, true, &client, &db)
            .await
            .unwrap();
        assert_eq!(summary, restored(BATCH_SIZE as usize));
    }

    #[tokio::test]
    async fn restore_keysetid_unrequested_outputs_do_not_extend_scan() {
        let (kid, mut client) = mock_restore(|keyset, _| unrequested_output(keyset));
        client
            .expect_post_restore()
            .times(EMPTY_RESPONSES_BEFORE_ABORT - 1)
            .returning(|_| Ok(vec![]));
        let db = MockPocketRepository::new();

        let client: Arc<dyn ClowderMintConnector> = Arc::new(client);
        let summary = restore_keysetid(&zero_seed(), kid, false, &client, &db)
            .await
            .unwrap();
        assert_eq!(summary, RestoreSummary::default());
    }

    #[tokio::test]
    async fn restore_batch_duplicate_check_state_y_skips_only_the_duplicate() {
        let result = restore_batch_summary(
            sign_all,
            |ys| {
                let mut states = all_unspent(ys);
                states.push(states[0].clone());
                states
            },
            BATCH_SIZE as usize,
        )
        .await;
        assert_eq!(result, summary(BATCH_SIZE as usize, 1));
    }

    #[tokio::test]
    async fn restore_batch_missing_check_state_y_stores_that_proof_as_pending() {
        let (kid, mut client) = mock_restore(sign_all);
        mock_check_state(&mut client, |mut ys| {
            ys.pop();
            all_unspent(ys)
        });
        let mut db = MockPocketRepository::new();
        db.expect_store_new()
            .times(BATCH_SIZE as usize - 1)
            .returning(|p| Ok(p.y().expect("proof should have y")));
        db.expect_store_pendingspent()
            .times(1)
            .returning(|p| Ok(p.y().expect("proof should have y")));
        let result = run_restore_batch(kid, client, &db).await.unwrap();
        assert_eq!(result, summary(BATCH_SIZE as usize, 0));
    }
}
