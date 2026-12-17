// ----- standard library imports
use std::{collections::BTreeMap, sync::Arc};
// ----- extra library imports
use bcr_common::cashu::CurrencyUnit;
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

/// The pockets of a wallet, one per currency unit, one of which serves calls that name no unit.
pub struct Pockets {
    default: CurrencyUnit,
    slots: PocketSlots,
}

impl Pockets {
    /// Panics if `slots` has no pocket for `default`: callers check the default unit against
    /// the mint's units before opening pockets.
    pub fn new(default: CurrencyUnit, slots: PocketSlots) -> Self {
        assert!(
            slots.contains_key(&default),
            "no pocket for the default unit {default}"
        );
        Self { default, slots }
    }

    /// The pocket of `unit`. The one place a unit the wallet does not hold is rejected.
    pub fn get(&self, unit: &CurrencyUnit) -> Result<&PocketSlot> {
        self.slots
            .get(unit)
            .ok_or_else(|| Error::InvalidCurrencyUnit(unit.to_string()))
    }

    pub fn default_unit(&self) -> &CurrencyUnit {
        &self.default
    }

    pub fn default_slot(&self) -> &PocketSlot {
        self.slots
            .get(&self.default)
            .expect("Pockets::new inserts the default slot")
    }

    #[cfg(test)]
    pub(crate) fn default_slot_mut(&mut self) -> &mut PocketSlot {
        self.slots
            .get_mut(&self.default)
            .expect("Pockets::new inserts the default slot")
    }

    /// The same pockets, swapping through `beta` (e.g. after a migration to a substitute mint).
    pub fn with_beta_provider(&self, beta: Arc<dyn BetaProvider>) -> Self {
        let slots = self
            .slots
            .iter()
            .map(|(unit, slot)| {
                let slot = PocketSlot {
                    pocket: slot.pocket.with_beta_provider(beta.clone()),
                    journal: slot.journal.clone(),
                };
                (unit.clone(), slot)
            })
            .collect();
        Self {
            default: self.default.clone(),
            slots,
        }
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
    fn default_is_the_slot_given_as_default() {
        let pockets = Pockets::new(
            CurrencyUnit::Eur,
            BTreeMap::from([(CurrencyUnit::Sat, slot()), (CurrencyUnit::Eur, slot())]),
        );
        assert_eq!(pockets.default_unit(), &CurrencyUnit::Eur);
        let default: *const PocketSlot = pockets.default_slot();
        let eur: *const PocketSlot = pockets.get(&CurrencyUnit::Eur).unwrap();
        assert_eq!(default, eur);
    }

    #[test]
    #[should_panic(expected = "no pocket for the default unit")]
    fn new_panics_without_a_pocket_for_the_default() {
        Pockets::new(
            CurrencyUnit::Eur,
            BTreeMap::from([(CurrencyUnit::Sat, slot())]),
        );
    }
}
