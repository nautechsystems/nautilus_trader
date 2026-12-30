// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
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

use nautilus_core::{UUID4, UnixNanos};

use crate::{
    events::OrderSubmitted,
    identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId, TraderId},
    stubs::{TestDefault, test_uuid},
};

/// Test-only fluent spec for [`OrderSubmitted`].
///
/// All fields carry sensible defaults so callers only set what differs.
/// `build()` constructs the event through [`OrderSubmitted::new`] so any future invariants
/// added to the production constructor are exercised by tests built on this spec.
#[derive(Clone, Debug, bon::Builder)]
#[builder(finish_fn = into_spec)]
pub struct OrderSubmittedSpec {
    #[builder(default = TraderId::test_default())]
    pub trader_id: TraderId,
    #[builder(default = StrategyId::test_default())]
    pub strategy_id: StrategyId,
    #[builder(default = InstrumentId::test_default())]
    pub instrument_id: InstrumentId,
    #[builder(default = ClientOrderId::test_default())]
    pub client_order_id: ClientOrderId,
    #[builder(default = AccountId::test_default())]
    pub account_id: AccountId,
    #[builder(default = test_uuid())]
    pub event_id: UUID4,
    #[builder(default = UnixNanos::default())]
    pub ts_event: UnixNanos,
    #[builder(default = UnixNanos::default())]
    pub ts_init: UnixNanos,
    pub causation_id: Option<UUID4>,
}

impl<S: order_submitted_spec_builder::IsComplete> OrderSubmittedSpecBuilder<S> {
    /// Builds the spec and constructs an [`OrderSubmitted`] through its production constructor.
    #[must_use]
    pub fn build(self) -> OrderSubmitted {
        let spec = self.into_spec();

        OrderSubmitted::new(
            spec.trader_id,
            spec.strategy_id,
            spec.instrument_id,
            spec.client_order_id,
            spec.account_id,
            spec.event_id,
            spec.ts_event,
            spec.ts_init,
            spec.causation_id,
        )
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::stubs::reset_test_uuid_rng;

    #[rstest]
    fn defaults_are_sensible() {
        // Pin the spec's no-arg defaults so accidental drift in any individual default surfaces here,
        // rather than as silent behavior change in downstream tests.
        let event = OrderSubmittedSpec::builder().build();
        assert_eq!(event.trader_id, TraderId::test_default());
        assert_eq!(event.strategy_id, StrategyId::test_default());
        assert_eq!(event.instrument_id, InstrumentId::test_default());
        assert_eq!(event.client_order_id, ClientOrderId::test_default());
        assert_eq!(event.account_id, AccountId::test_default());
        assert_eq!(event.ts_event, UnixNanos::default());
        assert_eq!(event.ts_init, UnixNanos::default());
    }

    #[rstest]
    fn overrides_apply_through_constructor() {
        let event = OrderSubmittedSpec::builder()
            .account_id(AccountId::from("SIM-002"))
            .ts_event(UnixNanos::from(1_000))
            .ts_init(UnixNanos::from(2_000))
            .build();

        assert_eq!(event.account_id, AccountId::from("SIM-002"));
        assert_eq!(event.ts_event, UnixNanos::from(1_000));
        assert_eq!(event.ts_init, UnixNanos::from(2_000));
        assert_eq!(event.trader_id, TraderId::test_default());
    }

    #[rstest]
    fn event_ids_are_unique_within_a_run() {
        reset_test_uuid_rng();
        let a = OrderSubmittedSpec::builder().build();
        let b = OrderSubmittedSpec::builder().build();
        let c = OrderSubmittedSpec::builder().build();
        assert_ne!(a.event_id, b.event_id);
        assert_ne!(b.event_id, c.event_id);
        assert_ne!(a.event_id, c.event_id);
    }

    #[rstest]
    fn event_id_sequence_is_reproducible() {
        // Reset before each draw so the comparison is run-order independent.
        reset_test_uuid_rng();
        let first_run: Vec<_> = (0..3)
            .map(|_| OrderSubmittedSpec::builder().build().event_id)
            .collect();

        reset_test_uuid_rng();
        let second_run: Vec<_> = (0..3)
            .map(|_| OrderSubmittedSpec::builder().build().event_id)
            .collect();

        assert_eq!(first_run, second_run);
    }
}
