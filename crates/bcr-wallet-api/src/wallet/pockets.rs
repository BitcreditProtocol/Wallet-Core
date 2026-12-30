// ----- standard library imports
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, RwLock},
};
// ----- extra library imports
use bcr_common::{
    cashu::CurrencyUnit,
    ecash::{self, KeySetInfo},
};
use bcr_wallet_persistence::MigrationJournalRepository;
// ----- local imports
use crate::{
    error::{Error, Result},
    pocket::{BetaProvider, unit::UnitPocketApi},
};

// ----- end imports

/// A unit's pocket and the journal of its proofs in flight to a substitute mint. Both live in
/// tables scoped to the unit, so they travel together.
pub struct PocketSlot {
    pub pocket: Box<dyn UnitPocketApi>,
    pub journal: Arc<dyn MigrationJournalRepository>,
}

/// A wallet's pockets by unit.
pub type PocketSlots = BTreeMap<CurrencyUnit, PocketSlot>;

/// Open the repositories and construct a pocket for a currency unit
pub type PocketFactory =
    dyn Fn(&CurrencyUnit, Arc<dyn BetaProvider>) -> Result<PocketSlot> + Send + Sync;

/// The units a mint's keysets offer. Auth keysets hold no money.
pub fn offered_units(keysets: &HashMap<ecash::Id, KeySetInfo>) -> BTreeSet<CurrencyUnit> {
    keysets
        .values()
        .map(|info| CurrencyUnit::from(info.unit))
        .filter(|unit| unit.to_string() != "auth")
        .collect()
}

/// The units a wallet holds a pocket for. The default one stays even when the mint drops it.
pub fn held_units(
    default: &CurrencyUnit,
    keysets: &HashMap<ecash::Id, KeySetInfo>,
) -> BTreeSet<CurrencyUnit> {
    let mut units = offered_units(keysets);
    units.insert(default.clone());
    units
}

/// The pockets of a wallet, one per currency unit, one of which serves calls that name no unit.
pub struct Pockets {
    default: CurrencyUnit,
    slots: RwLock<BTreeMap<CurrencyUnit, Arc<PocketSlot>>>,
}

impl Pockets {
    /// Panics if `slots` has no pocket for `default`: callers check the default unit against
    /// the mint's units before opening pockets.
    pub fn new(default: CurrencyUnit, slots: PocketSlots) -> Self {
        assert!(
            slots.contains_key(&default),
            "no pocket for the default unit {default}"
        );
        let slots = slots
            .into_iter()
            .map(|(unit, slot)| (unit, Arc::new(slot)))
            .collect();
        Self {
            default,
            slots: RwLock::new(slots),
        }
    }

    /// The pocket of `unit`. The one place a unit the wallet does not hold is rejected.
    pub fn get(&self, unit: &CurrencyUnit) -> Result<Arc<PocketSlot>> {
        self.slot(unit)
            .ok_or_else(|| Error::InvalidCurrencyUnit(unit.to_string()))
    }

    pub fn get_or_open(
        &self,
        unit: &CurrencyUnit,
        open: impl FnOnce() -> Result<PocketSlot>,
    ) -> Result<Arc<PocketSlot>> {
        let mut slots = self.slots.write().expect("pocket lock");
        if let Some(slot) = slots.get(unit) {
            return Ok(slot.clone());
        }
        let slot = Arc::new(open()?);
        slots.insert(unit.clone(), slot.clone());
        Ok(slot)
    }

    fn slot(&self, unit: &CurrencyUnit) -> Option<Arc<PocketSlot>> {
        self.slots.read().expect("pocket lock").get(unit).cloned()
    }

    /// The pocket of onchain mints and melts, which settle in bitcoin whatever the default unit.
    pub fn onchain(&self) -> Result<Arc<PocketSlot>> {
        self.slot(&CurrencyUnit::Sat).ok_or_else(|| {
            Error::Unsupported("onchain mint and melt need a mint that offers sat".into())
        })
    }

    pub fn default_unit(&self) -> &CurrencyUnit {
        &self.default
    }

    #[cfg(test)]
    pub(crate) fn default_slot(&self) -> Arc<PocketSlot> {
        self.slot(&self.default)
            .expect("Pockets::new inserts the default slot")
    }

    #[cfg(test)]
    pub(crate) fn default_slot_mut(&mut self) -> &mut PocketSlot {
        let slots = self.slots.get_mut().expect("pocket lock");
        let slot = slots
            .get_mut(&self.default)
            .expect("Pockets::new inserts the default slot");
        Arc::get_mut(slot).expect("the slot is not in use")
    }

    #[cfg(test)]
    pub(crate) fn insert(&mut self, unit: CurrencyUnit, slot: PocketSlot) {
        self.slots
            .get_mut()
            .expect("pocket lock")
            .insert(unit, Arc::new(slot));
    }

    /// Rebuilds the selected pockets with a new beta provider, reusing existing
    /// repositories and opening a pocket only when its unit is not already held
    pub fn rebuild_with_beta_provider(
        &self,
        units: impl IntoIterator<Item = CurrencyUnit>,
        beta: Arc<dyn BetaProvider>,
        factory: &PocketFactory,
    ) -> Result<Self> {
        let mut slots = PocketSlots::new();

        for unit in units {
            let slot = if let Some(existing) = self.slot(&unit) {
                PocketSlot {
                    pocket: existing.pocket.with_beta_provider(beta.clone()),
                    journal: existing.journal.clone(),
                }
            } else {
                factory(&unit, beta.clone())?
            };

            slots.insert(unit, slot);
        }

        Ok(Self::new(self.default.clone(), slots))
    }

    pub(crate) fn units(&self) -> impl Iterator<Item = CurrencyUnit> {
        self.iter().map(|(unit, _)| unit)
    }

    pub fn iter(&self) -> impl Iterator<Item = (CurrencyUnit, Arc<PocketSlot>)> + use<> {
        self.slots.read().expect("pocket lock").clone().into_iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pocket::test_utils::tests::MockUnitPocket;
    use bcr_wallet_persistence::MockMigrationJournalRepository;

    fn slot() -> PocketSlot {
        PocketSlot {
            pocket: Box::new(MockUnitPocket::new()),
            journal: Arc::new(MockMigrationJournalRepository::new()),
        }
    }

    #[test]
    fn get_rejects_a_unit_without_a_pocket() {
        let pockets = Pockets::new(
            CurrencyUnit::Sat,
            BTreeMap::from([(CurrencyUnit::Sat, slot())]),
        );
        assert!(pockets.get(&CurrencyUnit::Sat).is_ok());
        let err = pockets
            .get(&CurrencyUnit::Eur)
            .err()
            .expect("no eur pocket");
        assert!(matches!(err, Error::InvalidCurrencyUnit(u) if u == "eur"));
    }

    #[test]
    fn held_units_are_the_offered_ones_and_the_default_without_auth() {
        let keysets: HashMap<_, _> = ["sat", "auth"]
            .into_iter()
            .enumerate()
            .map(|(i, unit)| {
                let (info, _) =
                    crate::wallet::tests::test_keyset(CurrencyUnit::Usd, [i as u8; 32], None);
                let unit = ecash::CurrencyUnit::new(unit).unwrap();
                (info.id, KeySetInfo { unit, ..info })
            })
            .collect();
        assert_eq!(
            held_units(&CurrencyUnit::Eur, &keysets),
            BTreeSet::from([CurrencyUnit::Sat, CurrencyUnit::Eur])
        );
    }

    #[test]
    fn default_is_the_slot_given_as_default() {
        let pockets = Pockets::new(
            CurrencyUnit::Eur,
            BTreeMap::from([(CurrencyUnit::Sat, slot()), (CurrencyUnit::Eur, slot())]),
        );
        assert_eq!(pockets.default_unit(), &CurrencyUnit::Eur);
        let eur = pockets.get(&CurrencyUnit::Eur).unwrap();
        assert!(Arc::ptr_eq(&pockets.default_slot(), &eur));
    }

    #[test]
    #[should_panic(expected = "no pocket for the default unit")]
    fn new_panics_without_a_pocket_for_the_default() {
        Pockets::new(
            CurrencyUnit::Eur,
            BTreeMap::from([(CurrencyUnit::Sat, slot())]),
        );
    }

    #[test]
    fn rebuild_reuses_existing_slot_and_opens_missing_unit() {
        use crate::pocket::test_utils::tests::test_beta_provider;

        let mut sat_pocket = MockUnitPocket::new();
        sat_pocket
            .expect_with_beta_provider()
            .times(1)
            .returning(|_| Box::new(MockUnitPocket::new()));
        let original = Pockets::new(
            CurrencyUnit::Sat,
            PocketSlots::from([(
                CurrencyUnit::Sat,
                PocketSlot {
                    pocket: Box::new(sat_pocket),
                    journal: Arc::new(MockMigrationJournalRepository::new()),
                },
            )]),
        );

        let factory = |unit: &CurrencyUnit, _: Arc<dyn BetaProvider>| {
            assert_eq!(unit, &CurrencyUnit::Eur);
            Ok(slot())
        };

        let rebuilt = original
            .rebuild_with_beta_provider(
                [CurrencyUnit::Sat, CurrencyUnit::Eur],
                Arc::new(test_beta_provider()),
                &factory,
            )
            .unwrap();

        assert_eq!(rebuilt.default_unit(), &CurrencyUnit::Sat);
        assert_eq!(rebuilt.units().count(), 2);
        assert!(Arc::ptr_eq(
            &original.default_slot().journal,
            &rebuilt.default_slot().journal,
        ));
        assert!(rebuilt.get(&CurrencyUnit::Eur).is_ok());
    }
}
