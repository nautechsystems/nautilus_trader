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

//! Backend bindings for selected [`ExecutionAlgorithm`](super::ExecutionAlgorithm) facade methods.
//!
//! [`ExecutionAlgorithmBinding`] supplies the backing for `self.spawn_limit(...)` and
//! `self.submit_order(...)`. The blanket implementation for types implementing
//! [`ExecutionAlgorithm`](super::ExecutionAlgorithm) and
//! [`ExecutionAlgorithmNative`](super::ExecutionAlgorithmNative) uses native spawning and
//! submission. Authors without a native core can supply their own binding.
//!
//! The canonical facade methods document operation semantics, errors, and panics.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "errors and panics are documented on the canonical facade methods"
)]

use nautilus_core::UnixNanos;
use nautilus_model::{
    enums::{TimeInForce, TriggerType},
    identifiers::{ClientId, PositionId},
    orders::{LimitOrder, OrderAny, OrderError},
    types::{Price, Quantity},
};
use ustr::Ustr;

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this ExecutionAlgorithm method requires an ExecutionAlgorithmBinding implementation"
)]
pub trait ExecutionAlgorithmBinding {
    #[expect(clippy::too_many_arguments)]
    fn binding_spawn_limit(
        &mut self,
        primary: &mut OrderAny,
        quantity: Quantity,
        price: Price,
        time_in_force: TimeInForce,
        expire_time: Option<UnixNanos>,
        post_only: bool,
        reduce_only: bool,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        tags: Option<Vec<Ustr>>,
        reduce_primary: bool,
    ) -> Result<LimitOrder, OrderError>;

    fn binding_submit_order(
        &mut self,
        order: OrderAny,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
    ) -> anyhow::Result<()>;
}

#[cfg(test)]
mod tests {
    use nautilus_common::actor::DataActor;
    use nautilus_model::{
        enums::OrderType,
        events::OrderInitialized,
        identifiers::{ClientOrderId, InstrumentId},
        orders::{Order, builder::OrderTestBuilder},
    };
    use rstest::rstest;

    use super::{super::ExecutionAlgorithm, *};

    #[rstest]
    #[case(true, false, true, "3.00")]
    #[case(true, true, false, "7.25")]
    #[case(false, false, true, "3.00")]
    fn test_core_free_algorithm_spawns_then_submits(
        #[case] post_only: bool,
        #[case] reduce_only: bool,
        #[case] reduce_primary: bool,
        #[case] expected_primary_qty: &str,
    ) {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let primary_id = ClientOrderId::from("PRIMARY");
        let child_id = ClientOrderId::from("PRIMARY-E1");
        let quantity = Quantity::from("4.25");
        let price = Price::from("101.50");
        let mut primary = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .client_order_id(primary_id)
            .quantity(Quantity::from("7.25"))
            .build();
        let child = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(child_id)
            .exec_spawn_id(primary_id)
            .quantity(quantity)
            .price(price)
            .build();
        let expected_child = child.init_event().clone();

        let OrderAny::Limit(child) = child else {
            panic!("expected a limit order");
        };

        let mut submitted = None;
        let mut spawned = None;

        let mut algorithm = PortableAlgorithm {
            child: Some(child),
            spawned: &mut spawned,
            submitted: &mut submitted,
        };

        let time_in_force = TimeInForce::Gtd;
        let expire_time = Some(UnixNanos::from(1_800_000_000_000_000_000));
        let display_qty = Some(Quantity::from("1.50"));
        let emulation_trigger = Some(TriggerType::BidAsk);
        let tags = Some(vec![Ustr::from("slice-7")]);
        let position_id = Some(PositionId::from("POS-9"));
        let client_id = Some(ClientId::from("ROUTE-2"));

        let child = algorithm
            .spawn_limit(
                &mut primary,
                quantity,
                price,
                time_in_force,
                expire_time,
                post_only,
                reduce_only,
                display_qty,
                emulation_trigger,
                tags.clone(),
                reduce_primary,
            )
            .unwrap();
        let child = OrderAny::Limit(child);
        assert_eq!(primary.quantity(), Quantity::from(expected_primary_qty));
        assert_eq!(child.init_event(), &expected_child);
        assert!(algorithm.submitted.is_none());

        algorithm
            .submit_order(child, position_id, client_id)
            .unwrap();

        assert_eq!(
            spawned,
            Some((
                primary_id,
                quantity,
                price,
                time_in_force,
                expire_time,
                post_only,
                reduce_only,
                display_qty,
                emulation_trigger,
                tags,
                reduce_primary,
            ))
        );
        assert_eq!(submitted, Some((expected_child, position_id, client_id)));
    }

    type SpawnLimitArgs = (
        ClientOrderId,
        Quantity,
        Price,
        TimeInForce,
        Option<UnixNanos>,
        bool,
        bool,
        Option<Quantity>,
        Option<TriggerType>,
        Option<Vec<Ustr>>,
        bool,
    );

    struct PortableAlgorithm<'a> {
        child: Option<LimitOrder>,
        spawned: &'a mut Option<SpawnLimitArgs>,
        submitted: &'a mut Option<(OrderInitialized, Option<PositionId>, Option<ClientId>)>,
    }

    impl DataActor for PortableAlgorithm<'_> {}

    impl ExecutionAlgorithm for PortableAlgorithm<'_> {
        fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
            unreachable!()
        }
    }

    impl ExecutionAlgorithmBinding for PortableAlgorithm<'_> {
        fn binding_spawn_limit(
            &mut self,
            primary: &mut OrderAny,
            quantity: Quantity,
            price: Price,
            time_in_force: TimeInForce,
            expire_time: Option<UnixNanos>,
            post_only: bool,
            reduce_only: bool,
            display_qty: Option<Quantity>,
            emulation_trigger: Option<TriggerType>,
            tags: Option<Vec<Ustr>>,
            reduce_primary: bool,
        ) -> Result<LimitOrder, OrderError> {
            *self.spawned = Some((
                primary.client_order_id(),
                quantity,
                price,
                time_in_force,
                expire_time,
                post_only,
                reduce_only,
                display_qty,
                emulation_trigger,
                tags,
                reduce_primary,
            ));

            if reduce_primary {
                let remaining = primary.quantity() - quantity;
                primary.set_quantity(remaining);
            }

            Ok(self.child.take().unwrap())
        }

        fn binding_submit_order(
            &mut self,
            order: OrderAny,
            position_id: Option<PositionId>,
            client_id: Option<ClientId>,
        ) -> anyhow::Result<()> {
            *self.submitted = Some((OrderInitialized::from(&order), position_id, client_id));
            Ok(())
        }
    }
}
