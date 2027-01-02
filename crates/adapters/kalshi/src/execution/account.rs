// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

use std::collections::HashMap;

use anyhow::Context;
use nautilus_model::{
    enums::OrderSide,
    identifiers::{ClientOrderId, VenueOrderId},
    types::{AccountBalance, Currency, Money},
};
use rust_decimal::Decimal;

#[derive(Clone, Debug)]
pub(super) struct AccountLedger {
    total: Option<Decimal>,
    reservations: HashMap<ReservationId, Decimal>,
}

impl AccountLedger {
    pub(super) fn new() -> Self {
        Self {
            total: None,
            reservations: HashMap::new(),
        }
    }

    pub(super) fn total_is_unknown(&self) -> bool {
        self.total.is_none()
    }

    pub(super) fn rebase(&mut self) {
        self.total = None;
    }

    pub(super) fn refresh(
        &mut self,
        total: Decimal,
        reservations: HashMap<ReservationId, Decimal>,
    ) -> anyhow::Result<()> {
        balance(total, &reservations)?;
        self.total = Some(total);
        self.reservations = reservations;
        Ok(())
    }

    pub(super) fn reserve(&mut self, id: ClientOrderId, amount: Decimal) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.reservations.contains_key(&ReservationId::Client(id)),
            "Kalshi command already owns funds"
        );
        self.reservations.insert(ReservationId::Client(id), amount);
        Ok(())
    }

    pub(super) fn balance(&self) -> anyhow::Result<AccountBalance> {
        balance(
            self.total.context("Kalshi cash is not initialized")?,
            &self.reservations,
        )
    }

    pub(super) fn release(&mut self, client_order_id: ClientOrderId) {
        self.reservations
            .remove(&ReservationId::Client(client_order_id));
    }

    pub(super) fn client_reservation(&self, id: ClientOrderId) -> Option<Decimal> {
        self.reservations.get(&ReservationId::Client(id)).copied()
    }

    pub(super) fn has_external(&self, venue_order_id: VenueOrderId) -> bool {
        self.reservations
            .contains_key(&ReservationId::Venue(venue_order_id))
    }
}

// Holds report order principal; Kalshi charges fees on fills and enforces funding itself
pub(super) fn hold(side: OrderSide, qty: Decimal, price: Decimal) -> anyhow::Result<Decimal> {
    let principal = if side == OrderSide::Buy {
        price
    } else {
        Decimal::ONE - price
    };

    principal
        .checked_mul(qty)
        .context("Kalshi admission hold overflow")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum ReservationId {
    Client(ClientOrderId),
    Venue(VenueOrderId),
}

fn balance(
    total: Decimal,
    reservations: &HashMap<ReservationId, Decimal>,
) -> anyhow::Result<AccountBalance> {
    anyhow::ensure!(total >= Decimal::ZERO, "negative Kalshi balance");
    let mut locked = Decimal::ZERO;

    for amount in reservations.values() {
        anyhow::ensure!(*amount >= Decimal::ZERO, "negative Kalshi admission hold");
        locked = locked
            .checked_add(*amount)
            .context("Kalshi hold overflow")?;
    }

    // Holds report committed cash; Kalshi rejects an order the venue balance cannot fund
    let locked = locked.min(total);
    let free = total
        .checked_sub(locked)
        .context("Kalshi free cash overflow")?;
    let currency = Currency::USD();
    let total = Money::from_decimal_exact(total, currency)?;
    let locked = Money::from_decimal_exact(locked, currency)?;
    let free = Money::from_decimal_exact(free, currency)?;
    Ok(AccountBalance::new_checked(total, locked, free)?)
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use rstest::rstest;

    use super::*;

    fn amount(value: &str) -> Decimal {
        Decimal::from_str(value).unwrap()
    }

    fn initialized() -> AccountLedger {
        let mut ledger = AccountLedger::new();
        ledger.refresh(amount("1.0001"), HashMap::new()).unwrap();
        ledger
    }

    #[rstest]
    fn reservations_report_locked_cash_up_to_the_total() {
        let mut ledger = initialized();
        let external = ReservationId::Venue(VenueOrderId::from("external"));
        ledger
            .refresh(
                amount("1.0001"),
                HashMap::from([(external, amount("0.25"))]),
            )
            .unwrap();
        let id = ClientOrderId::from("pending");
        ledger.reserve(id, amount("0.600001")).unwrap();
        let held = ledger.balance().unwrap();
        assert_eq!(held.total.as_decimal(), amount("1.0001"));
        assert_eq!(held.locked.as_decimal(), amount("0.850001"));
        assert_eq!(held.free.as_decimal(), amount("0.150099"));
        assert_eq!(
            ledger.reserve(id, amount("0.01")).unwrap_err().to_string(),
            "Kalshi command already owns funds"
        );
        let competing = ClientOrderId::from("competing");
        ledger.reserve(competing, amount("0.150100")).unwrap();
        let over = ledger.balance().unwrap();
        assert_eq!(over.locked.as_decimal(), amount("1.0001"));
        assert_eq!(over.free.as_decimal(), Decimal::ZERO);
        ledger.release(competing);
        assert_eq!(ledger.balance().unwrap(), held);
        ledger.release(id);
        let balance = ledger.balance().unwrap();
        assert_eq!(balance.locked.as_decimal(), amount("0.25"));
        assert_eq!(balance.free.as_decimal(), amount("0.7501"));
    }

    #[rstest]
    fn concurrent_reservations_report_locked_cash_up_to_the_total() {
        let ledger = std::sync::Arc::new(std::sync::Mutex::new(initialized()));
        let start = std::sync::Arc::new(std::sync::Barrier::new(3));

        let handles = ["concurrent-a", "concurrent-b"].map(|id| {
            let ledger = std::sync::Arc::clone(&ledger);
            let start = std::sync::Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                ledger
                    .lock()
                    .unwrap()
                    .reserve(ClientOrderId::from(id), amount("0.600001"))
            })
        });

        start.wait();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert!(results.iter().all(Result::is_ok));
        let ledger = ledger.lock().unwrap();
        assert_eq!(
            ledger.reservations,
            HashMap::from([
                (
                    ReservationId::Client(ClientOrderId::from("concurrent-a")),
                    amount("0.600001")
                ),
                (
                    ReservationId::Client(ClientOrderId::from("concurrent-b")),
                    amount("0.600001")
                ),
            ])
        );
        let balance = ledger.balance().unwrap();
        assert_eq!(balance.total.as_decimal(), amount("1.0001"));
        assert_eq!(balance.locked.as_decimal(), amount("1.0001"));
        assert_eq!(balance.free.as_decimal(), Decimal::ZERO);
    }

    #[rstest]
    fn exact_balance_survives_without_rounding() {
        let mut ledger = initialized();
        let id = ClientOrderId::from("O-003");
        let reservations = HashMap::from([(ReservationId::Client(id), amount("0.123456"))]);
        ledger.refresh(amount("0.900099"), reservations).unwrap();
        let balance = ledger.balance().unwrap();
        assert_eq!(balance.total.as_decimal(), amount("0.900099"));
        assert_eq!(balance.locked.as_decimal(), amount("0.123456"));
        assert_eq!(balance.free.as_decimal(), amount("0.776643"));
        assert_eq!(balance.currency, Currency::USD());
        ledger.release(id);
        assert_eq!(ledger.reservations, HashMap::new());
        assert_eq!(ledger.total, Some(amount("0.900099")));
    }

    #[rstest]
    #[case::negative_hold("1.0001", "-0.300001", "negative Kalshi admission hold")]
    #[case::negative_cash("-0.0001", "0.25", "negative Kalshi balance")]
    fn failed_refresh_leaves_the_ledger_unchanged(
        #[case] total: &str,
        #[case] hold: &str,
        #[case] expected: &str,
    ) {
        let mut ledger = initialized();
        let id = ClientOrderId::from("O-004");
        let reservations = HashMap::from([(ReservationId::Client(id), amount("0.800001"))]);
        ledger
            .refresh(amount("1.0001"), reservations.clone())
            .unwrap();
        assert_eq!(
            ledger
                .refresh(
                    amount(total),
                    HashMap::from([
                        (ReservationId::Client(id), amount("0.800001")),
                        (
                            ReservationId::Client(ClientOrderId::from("O-005")),
                            amount(hold)
                        )
                    ])
                )
                .unwrap_err()
                .to_string(),
            expected
        );
        assert_eq!(ledger.total, Some(amount("1.0001")));
        assert_eq!(ledger.reservations, reservations);
    }

    #[rstest]
    fn authoritative_cash_change_keeps_existing_holds() {
        let mut ledger = initialized();
        let id = ClientOrderId::from("O-006");
        let holds = HashMap::from([(ReservationId::Client(id), amount("0.123456"))]);
        ledger.refresh(amount("1.0001"), holds.clone()).unwrap();
        ledger.refresh(amount("2.0002"), holds.clone()).unwrap();
        let balance = ledger.balance().unwrap();
        assert_eq!(balance.total.as_decimal(), amount("2.0002"));
        assert_eq!(balance.locked.as_decimal(), amount("0.123456"));
        assert_eq!(balance.free.as_decimal(), amount("1.876744"));
        assert_eq!(ledger.reservations, holds);
    }

    #[rstest]
    fn client_release_preserves_an_external_reservation_with_the_same_text() {
        let mut ledger = initialized();
        let id = ClientOrderId::from("same-id");
        let external = ReservationId::Venue(VenueOrderId::from("same-id"));
        let reservations = HashMap::from([
            (ReservationId::Client(id), amount("0.123456")),
            (external, amount("0.234567")),
        ]);
        ledger.refresh(amount("1.0001"), reservations).unwrap();
        ledger.release(id);
        let balance = ledger.balance().unwrap();
        assert_eq!(
            ledger.reservations,
            HashMap::from([(external, amount("0.234567"))])
        );
        assert_eq!(balance.total.as_decimal(), amount("1.0001"));
        assert_eq!(balance.locked.as_decimal(), amount("0.234567"));
        assert_eq!(balance.free.as_decimal(), amount("0.765533"));
    }

    #[rstest]
    fn rebase_forgets_cash_without_releasing_holds() {
        let mut ledger = initialized();
        let id = ClientOrderId::from("pending");
        let holds = HashMap::from([(ReservationId::Client(id), amount("0.25"))]);
        ledger.refresh(amount("1.0001"), holds.clone()).unwrap();
        ledger.rebase();
        assert!(ledger.total_is_unknown());
        assert_eq!(ledger.reservations, holds);
        assert_eq!(
            ledger.balance().unwrap_err().to_string(),
            "Kalshi cash is not initialized"
        );
    }
}
