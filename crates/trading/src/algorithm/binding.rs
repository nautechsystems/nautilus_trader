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

//! Backend bindings for selected [`ExecutionAlgorithm`](super::ExecutionAlgorithm) facade methods.
//!
//! - **Native algorithms**, which implement [`ExecutionAlgorithm`](super::ExecutionAlgorithm) and
//!   [`ExecutionAlgorithmNative`](super::ExecutionAlgorithmNative), use the provided
//!   implementations.
//! - **Algorithms without a native core** implement the traits required by the facade methods they
//!   use. A binding can delegate to the same facade method on a native algorithm.
//! - **Native wrappers** can call [`subscribe_to_strategy_events_native`] on a core to install
//!   strategy event handlers for the concrete registered algorithm type.
//!
//! Method override semantics match across native and delegating algorithms:
//!
//! - **Facade overrides**: Overriding a facade method applies only to direct calls to that method.
//! - **Internal and runtime operations**: Native implementations and bindings that delegate to them
//!   bypass facade overrides and call the native implementations directly for command execution,
//!   spawn reduction tracking, emulation refusal restoration, event maintenance, reset cleanup,
//!   and pending/cancel event generation.
//! - **Command callbacks**: Bypassing facade overrides still invokes
//!   [`ExecutionAlgorithm::on_order`](super::ExecutionAlgorithm::on_order),
//!   [`ExecutionAlgorithm::on_order_list`](super::ExecutionAlgorithm::on_order_list),
//!   [`ExecutionAlgorithm::handle_modify_order`](super::ExecutionAlgorithm::handle_modify_order),
//!   and [`ExecutionAlgorithm::handle_cancel_order`](super::ExecutionAlgorithm::handle_cancel_order).
//! - **Event callbacks**:
//!   [`ExecutionAlgorithm::handle_order_event`](super::ExecutionAlgorithm::handle_order_event) and
//!   [`ExecutionAlgorithm::handle_position_event`](super::ExecutionAlgorithm::handle_position_event)
//!   overrides still run at runtime, and order and position hooks run when framework maintenance
//!   admits the event.
//!
//! The canonical facade methods document operation semantics, errors, and panics.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "errors and panics are documented on the canonical facade methods"
)]

use nautilus_core::{Params, UnixNanos};
use nautilus_model::{
    enums::{TimeInForce, TriggerType},
    identifiers::{ClientId, ClientOrderId, ExecAlgorithmId, PositionId, StrategyId},
    orders::{LimitOrder, MarketOrder, MarketToLimitOrder, OrderAny, OrderError},
    types::{Price, Quantity},
};
use ustr::Ustr;

#[doc(hidden)]
pub use super::subscribe_to_strategy_events_native;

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

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this ExecutionAlgorithm method requires an ExecutionAlgorithmIdentityBinding implementation"
)]
pub trait ExecutionAlgorithmIdentityBinding {
    fn binding_exec_algorithm_id(&self) -> ExecAlgorithmId;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this ExecutionAlgorithm method requires an ExecutionAlgorithmSubmitParamsBinding implementation"
)]
pub trait ExecutionAlgorithmSubmitParamsBinding {
    fn binding_submit_params(&self, primary_id: &ClientOrderId) -> Option<Params>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this ExecutionAlgorithm method requires an ExecutionAlgorithmSpawnBinding implementation"
)]
pub trait ExecutionAlgorithmSpawnBinding {
    fn binding_spawn_market(
        &mut self,
        primary: &mut OrderAny,
        quantity: Quantity,
        time_in_force: TimeInForce,
        reduce_only: bool,
        tags: Option<Vec<Ustr>>,
        reduce_primary: bool,
    ) -> Result<MarketOrder, OrderError>;

    #[expect(
        clippy::too_many_arguments,
        reason = "matches the spawn_market_to_limit facade signature"
    )]
    fn binding_spawn_market_to_limit(
        &mut self,
        primary: &mut OrderAny,
        quantity: Quantity,
        time_in_force: TimeInForce,
        expire_time: Option<UnixNanos>,
        reduce_only: bool,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        tags: Option<Vec<Ustr>>,
        reduce_primary: bool,
    ) -> Result<MarketToLimitOrder, OrderError>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this ExecutionAlgorithm method requires an ExecutionAlgorithmPrimaryBinding implementation"
)]
pub trait ExecutionAlgorithmPrimaryBinding {
    fn binding_reduce_primary_order(&mut self, primary: &mut OrderAny, spawn_qty: Quantity);

    fn binding_restore_primary_order_quantity(
        &mut self,
        order: &OrderAny,
        refused_before_submission: bool,
    );

    fn binding_rededuct_late_spawn_fill(&mut self, order: &OrderAny);
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this ExecutionAlgorithm method requires an ExecutionAlgorithmOrderBinding implementation"
)]
pub trait ExecutionAlgorithmOrderBinding {
    fn binding_deny_order(&mut self, order: &OrderAny, reason: Ustr) -> anyhow::Result<()>;

    fn binding_modify_order(
        &mut self,
        order: &mut OrderAny,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        client_id: Option<ClientId>,
    ) -> anyhow::Result<()>;

    fn binding_modify_order_in_place(
        &mut self,
        order: &mut OrderAny,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
    ) -> anyhow::Result<()>;

    fn binding_cancel_order(
        &mut self,
        order: &mut OrderAny,
        client_id: Option<ClientId>,
    ) -> anyhow::Result<()>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this ExecutionAlgorithm method requires an ExecutionAlgorithmSubscriptionBinding implementation"
)]
pub trait ExecutionAlgorithmSubscriptionBinding {
    fn binding_subscribe_to_strategy_events(&mut self, strategy_id: StrategyId);
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this ExecutionAlgorithm method requires an ExecutionAlgorithmUnsubscribeBinding implementation"
)]
pub trait ExecutionAlgorithmUnsubscribeBinding {
    fn binding_unsubscribe_all_strategy_events(&mut self);
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use nautilus_common::{
        actor::{
            DataActor, DataActorCore, DataActorNative,
            registry::{get_actor_unchecked, register_actor},
        },
        cache::Cache,
        clock::VirtualClock,
        component::Component,
        msgbus,
    };
    use nautilus_core::UUID4;
    use nautilus_model::{
        enums::{OrderType, PositionAdjustmentType},
        events::{OrderDenied, OrderEventAny, OrderInitialized, PositionAdjusted, PositionEvent},
        identifiers::{AccountId, ClientOrderId, InstrumentId, PositionId, TraderId},
        orders::{Order, builder::OrderTestBuilder},
    };
    use rstest::rstest;

    use super::{
        super::{ExecutionAlgorithm, ExecutionAlgorithmCore, ExecutionAlgorithmNative},
        *,
    };
    use crate::{ExecutionAlgorithmConfig, TwapAlgorithm, nautilus_execution_algorithm};

    #[rstest]
    fn canonical_facades_require_only_binding_traits() {
        assert_binding_signatures::<TwapAlgorithm>();
        assert_binding_signatures::<FullPortableAlgorithm>();
        let _ = assert_non_static_unsubscribe;
    }

    struct NonDebugNonStaticAlgorithm<'a> {
        core: ExecutionAlgorithmCore,
        _marker: &'a (),
    }

    impl DataActor for NonDebugNonStaticAlgorithm<'_> {}

    impl DataActorNative for NonDebugNonStaticAlgorithm<'_> {
        fn core(&self) -> &DataActorCore {
            &self.core.actor
        }

        fn core_mut(&mut self) -> &mut DataActorCore {
            &mut self.core.actor
        }
    }

    impl ExecutionAlgorithmNative for NonDebugNonStaticAlgorithm<'_> {
        fn exec_algorithm_core(&self) -> &ExecutionAlgorithmCore {
            &self.core
        }

        fn exec_algorithm_core_mut(&mut self) -> &mut ExecutionAlgorithmCore {
            &mut self.core
        }
    }

    impl ExecutionAlgorithm for NonDebugNonStaticAlgorithm<'_> {
        fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn assert_non_static_unsubscribe(algo: &mut NonDebugNonStaticAlgorithm<'_>) {
        assert_unsized_unsubscribe(algo);
    }

    fn assert_unsized_unsubscribe<T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized>(
        algo: &mut T,
    ) {
        algo.unsubscribe_all_strategy_events();
    }

    #[expect(
        clippy::type_complexity,
        reason = "explicit facade signature assertions"
    )]
    fn assert_binding_signatures<T>()
    where
        T: ExecutionAlgorithm
            + ExecutionAlgorithmBinding
            + ExecutionAlgorithmIdentityBinding
            + ExecutionAlgorithmSubmitParamsBinding
            + ExecutionAlgorithmSpawnBinding
            + ExecutionAlgorithmPrimaryBinding
            + ExecutionAlgorithmOrderBinding
            + ExecutionAlgorithmSubscriptionBinding
            + ExecutionAlgorithmUnsubscribeBinding,
    {
        let _: fn(&T) -> ExecAlgorithmId = T::id;
        let _: fn(&T, &ClientOrderId) -> Option<Params> = T::submit_params;
        let _: fn(
            &mut T,
            &mut OrderAny,
            Quantity,
            TimeInForce,
            bool,
            Option<Vec<Ustr>>,
            bool,
        ) -> Result<MarketOrder, OrderError> = T::spawn_market;
        let _: fn(
            &mut T,
            &mut OrderAny,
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
        ) -> Result<LimitOrder, OrderError> = T::spawn_limit;
        let _: fn(
            &mut T,
            &mut OrderAny,
            Quantity,
            TimeInForce,
            Option<UnixNanos>,
            bool,
            Option<Quantity>,
            Option<TriggerType>,
            Option<Vec<Ustr>>,
            bool,
        ) -> Result<MarketToLimitOrder, OrderError> = T::spawn_market_to_limit;
        let _: fn(&mut T, &mut OrderAny, Quantity) = T::reduce_primary_order;
        let _: fn(&mut T, &OrderAny, bool) = T::restore_primary_order_quantity;
        let _: fn(&mut T, &OrderAny) = T::rededuct_late_spawn_fill;
        let _: fn(&mut T, OrderAny, Option<PositionId>, Option<ClientId>) -> anyhow::Result<()> =
            T::submit_order;
        let _: fn(&mut T, &OrderAny, Ustr) -> anyhow::Result<()> = T::deny_order;
        let _: fn(
            &mut T,
            &mut OrderAny,
            Option<Quantity>,
            Option<Price>,
            Option<Price>,
            Option<ClientId>,
        ) -> anyhow::Result<()> = T::modify_order;
        let _: fn(
            &mut T,
            &mut OrderAny,
            Option<Quantity>,
            Option<Price>,
            Option<Price>,
        ) -> anyhow::Result<()> = T::modify_order_in_place;
        let _: fn(&mut T, &mut OrderAny, Option<ClientId>) -> anyhow::Result<()> = T::cancel_order;
        let _: fn(&mut T, StrategyId) = T::subscribe_to_strategy_events;
        let _: fn(&mut T) = T::unsubscribe_all_strategy_events;
    }

    #[rstest]
    fn test_core_free_algorithm_forwards_every_binding_operation() {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let primary_id = ClientOrderId::from("PRIMARY");
        let strategy_id = StrategyId::from("S-001");
        let algo_id = ExecAlgorithmId::from("PORTABLE-ALGO");
        let params = Params::new([("horizon_secs".to_string(), serde_json::json!(60))].into());

        let mut primary = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(primary_id)
            .quantity(Quantity::from("10.00"))
            .price(Price::from("100.00"))
            .build();
        let market_child = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("PRIMARY-E1"))
            .exec_spawn_id(primary_id)
            .quantity(Quantity::from("2.00"))
            .build();

        let OrderAny::Market(market_child) = market_child else {
            panic!("expected a market order");
        };

        let mtl_child = OrderTestBuilder::new(OrderType::MarketToLimit)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("PRIMARY-E2"))
            .exec_spawn_id(primary_id)
            .quantity(Quantity::from("3.00"))
            .build();

        let OrderAny::MarketToLimit(mtl_child) = mtl_child else {
            panic!("expected a market-to-limit order");
        };

        let mut algorithm = FullPortableAlgorithm {
            algo_id,
            stored_primary_id: primary_id,
            stored_params: Some(params.clone()),
            market_child: Some(market_child),
            mtl_child: Some(mtl_child),
            calls: Vec::new(),
        };

        assert_eq!(algorithm.id(), algo_id);
        assert_eq!(algorithm.submit_params(&primary_id), Some(params));
        assert_eq!(
            algorithm.submit_params(&ClientOrderId::from("UNKNOWN")),
            None,
        );

        let spawned_market = algorithm
            .spawn_market(
                &mut primary,
                Quantity::from("2.00"),
                TimeInForce::Ioc,
                true,
                Some(vec![Ustr::from("m1")]),
                true,
            )
            .unwrap();
        assert_eq!(
            spawned_market.client_order_id(),
            ClientOrderId::from("PRIMARY-E1")
        );

        let spawned_mtl = algorithm
            .spawn_market_to_limit(
                &mut primary,
                Quantity::from("3.00"),
                TimeInForce::Gtd,
                Some(UnixNanos::from(1_800_000_000_000_000_000)),
                false,
                Some(Quantity::from("1.00")),
                Some(TriggerType::Default),
                Some(vec![Ustr::from("mtl1")]),
                false,
            )
            .unwrap();
        assert_eq!(
            spawned_mtl.client_order_id(),
            ClientOrderId::from("PRIMARY-E2")
        );

        algorithm.reduce_primary_order(&mut primary, Quantity::from("1.50"));
        algorithm.restore_primary_order_quantity(&primary, true);
        algorithm.rededuct_late_spawn_fill(&primary);
        algorithm
            .deny_order(&primary, Ustr::from("INVALID_PARAMS"))
            .unwrap();
        algorithm
            .modify_order(
                &mut primary,
                Some(Quantity::from("4.00")),
                Some(Price::from("101.00")),
                Some(Price::from("99.50")),
                Some(ClientId::from("BINANCE")),
            )
            .unwrap();
        algorithm
            .modify_order_in_place(
                &mut primary,
                Some(Quantity::from("3.50")),
                Some(Price::from("102.00")),
                Some(Price::from("98.50")),
            )
            .unwrap();
        algorithm
            .cancel_order(&mut primary, Some(ClientId::from("BINANCE")))
            .unwrap();
        algorithm.subscribe_to_strategy_events(strategy_id);
        algorithm.unsubscribe_all_strategy_events();

        assert_eq!(
            algorithm.calls,
            vec![
                "spawn_market:PRIMARY:2.00:IOC:true:[m1]:true",
                "spawn_market_to_limit:PRIMARY:3.00:GTD:Some(1800000000000000000):false:Some(\"1.00\"):Some(\"DEFAULT\"):[mtl1]:false",
                "reduce_primary_order:PRIMARY:1.50",
                "restore_primary_order_quantity:PRIMARY:true",
                "rededuct_late_spawn_fill:PRIMARY",
                "deny_order:PRIMARY:INVALID_PARAMS",
                "modify_order:PRIMARY:4.00:101.00:99.50:BINANCE",
                "modify_order_in_place:PRIMARY:3.50:102.00:98.50",
                "cancel_order:PRIMARY:BINANCE",
                "subscribe_to_strategy_events:S-001",
                "unsubscribe_all_strategy_events",
            ]
        );
    }

    #[derive(Debug)]
    struct NativeMacroAlgorithm {
        core: ExecutionAlgorithmCore,
    }

    impl DataActor for NativeMacroAlgorithm {}

    nautilus_execution_algorithm!(NativeMacroAlgorithm, {
        fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
            Ok(())
        }
    });

    #[rstest]
    fn native_macro_algorithm_satisfies_all_bindings() {
        assert_binding_signatures::<NativeMacroAlgorithm>();
    }

    #[rstest]
    fn test_subscribe_to_strategy_events_native_delivers_order_and_position_events_and_deduplicates()
     {
        #[derive(Debug)]
        struct RecordingNativeAlgorithm {
            core: ExecutionAlgorithmCore,
            orders: usize,
            positions: usize,
        }

        impl DataActor for RecordingNativeAlgorithm {}

        nautilus_execution_algorithm!(RecordingNativeAlgorithm, {
            fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
                Ok(())
            }

            fn on_order_event(&mut self, _event: OrderEventAny) {
                self.orders += 1;
            }

            fn on_position_event(&mut self, _event: PositionEvent) {
                self.positions += 1;
            }
        });

        let algo_id = ExecAlgorithmId::from(format!("SUB-NATIVE-{}", UUID4::new()));
        let strategy_id = StrategyId::from(format!("S-SUB-{}", UUID4::new()));
        let trader_id = TraderId::from("TRADER-001");
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let client_order_id = ClientOrderId::from("O-SUB-1");

        let mut algo = RecordingNativeAlgorithm {
            core: ExecutionAlgorithmCore::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(algo_id),
                ..Default::default()
            }),
            orders: 0,
            positions: 0,
        };

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .quantity(Quantity::from("1.0"))
            .exec_algorithm_id(algo_id)
            .exec_spawn_id(client_order_id)
            .build();
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        algo.core.register(trader_id, clock, cache).unwrap();
        Component::initialize(&mut algo).unwrap();
        Component::start(&mut algo).unwrap();

        // Duplicate native subscription must install handlers only once
        subscribe_to_strategy_events_native::<RecordingNativeAlgorithm>(
            &mut algo.core,
            strategy_id,
        );
        subscribe_to_strategy_events_native::<RecordingNativeAlgorithm>(
            &mut algo.core,
            strategy_id,
        );
        assert!(algo.core.is_strategy_subscribed(&strategy_id));

        let actor_key = algo_id.inner();
        register_actor(algo);

        let order_event = OrderEventAny::Denied(OrderDenied::new(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            Ustr::from("DENIED"),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        ));

        let position_event = PositionEvent::PositionAdjusted(PositionAdjusted {
            trader_id,
            strategy_id,
            instrument_id,
            position_id: PositionId::from("P-SUB-1"),
            account_id: AccountId::from("BINANCE-001"),
            adjustment_type: PositionAdjustmentType::Funding,
            quantity_change: None,
            pnl_change: None,
            reason: None,
            event_id: UUID4::new(),
            ts_event: UnixNanos::from(2),
            ts_init: UnixNanos::from(2),
        });

        msgbus::publish_order_event(format!("events.order.{strategy_id}").into(), &order_event);
        msgbus::publish_position_event(
            format!("events.position.{strategy_id}").into(),
            &position_event,
        );

        let mut registered = get_actor_unchecked::<RecordingNativeAlgorithm>(&actor_key);
        assert_eq!(registered.orders, 1);
        assert_eq!(registered.positions, 1);

        registered.unsubscribe_all_strategy_events();
        assert!(!registered.core.is_strategy_subscribed(&strategy_id));

        msgbus::publish_order_event(format!("events.order.{strategy_id}").into(), &order_event);
        msgbus::publish_position_event(
            format!("events.position.{strategy_id}").into(),
            &position_event,
        );
        assert_eq!(registered.orders, 1);
        assert_eq!(registered.positions, 1);
    }

    struct FullPortableAlgorithm {
        algo_id: ExecAlgorithmId,
        stored_primary_id: ClientOrderId,
        stored_params: Option<Params>,
        market_child: Option<MarketOrder>,
        mtl_child: Option<MarketToLimitOrder>,
        calls: Vec<String>,
    }

    impl DataActor for FullPortableAlgorithm {}

    impl ExecutionAlgorithm for FullPortableAlgorithm {
        fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
            Ok(())
        }
    }

    impl ExecutionAlgorithmBinding for FullPortableAlgorithm {
        fn binding_spawn_limit(
            &mut self,
            _primary: &mut OrderAny,
            _quantity: Quantity,
            _price: Price,
            _time_in_force: TimeInForce,
            _expire_time: Option<UnixNanos>,
            _post_only: bool,
            _reduce_only: bool,
            _display_qty: Option<Quantity>,
            _emulation_trigger: Option<TriggerType>,
            _tags: Option<Vec<Ustr>>,
            _reduce_primary: bool,
        ) -> Result<LimitOrder, OrderError> {
            unreachable!()
        }

        fn binding_submit_order(
            &mut self,
            _order: OrderAny,
            _position_id: Option<PositionId>,
            _client_id: Option<ClientId>,
        ) -> anyhow::Result<()> {
            unreachable!()
        }
    }

    impl ExecutionAlgorithmIdentityBinding for FullPortableAlgorithm {
        fn binding_exec_algorithm_id(&self) -> ExecAlgorithmId {
            self.algo_id
        }
    }

    impl ExecutionAlgorithmSubmitParamsBinding for FullPortableAlgorithm {
        fn binding_submit_params(&self, primary_id: &ClientOrderId) -> Option<Params> {
            (*primary_id == self.stored_primary_id)
                .then(|| self.stored_params.clone())
                .flatten()
        }
    }

    impl ExecutionAlgorithmSpawnBinding for FullPortableAlgorithm {
        fn binding_spawn_market(
            &mut self,
            primary: &mut OrderAny,
            quantity: Quantity,
            time_in_force: TimeInForce,
            reduce_only: bool,
            tags: Option<Vec<Ustr>>,
            reduce_primary: bool,
        ) -> Result<MarketOrder, OrderError> {
            let tag_list = tags
                .unwrap_or_default()
                .into_iter()
                .map(|tag| tag.to_string())
                .collect::<Vec<_>>()
                .join(",");
            self.calls.push(format!(
                "spawn_market:{}:{quantity}:{time_in_force}:{reduce_only}:[{tag_list}]:{reduce_primary}",
                primary.client_order_id(),
            ));
            Ok(self.market_child.take().unwrap())
        }

        fn binding_spawn_market_to_limit(
            &mut self,
            primary: &mut OrderAny,
            quantity: Quantity,
            time_in_force: TimeInForce,
            expire_time: Option<UnixNanos>,
            reduce_only: bool,
            display_qty: Option<Quantity>,
            emulation_trigger: Option<TriggerType>,
            tags: Option<Vec<Ustr>>,
            reduce_primary: bool,
        ) -> Result<MarketToLimitOrder, OrderError> {
            let expire_str = expire_time.map(|ts| ts.as_u64());
            let display_str = display_qty.map(|qty| qty.to_string());
            let trigger_str = emulation_trigger.map(|trigger| trigger.to_string());
            let tag_list = tags
                .unwrap_or_default()
                .into_iter()
                .map(|tag| tag.to_string())
                .collect::<Vec<_>>()
                .join(",");
            self.calls.push(format!(
                "spawn_market_to_limit:{}:{quantity}:{time_in_force}:{expire_str:?}:{reduce_only}:{display_str:?}:{trigger_str:?}:[{tag_list}]:{reduce_primary}",
                primary.client_order_id(),
            ));
            Ok(self.mtl_child.take().unwrap())
        }
    }

    impl ExecutionAlgorithmPrimaryBinding for FullPortableAlgorithm {
        fn binding_reduce_primary_order(&mut self, primary: &mut OrderAny, spawn_qty: Quantity) {
            self.calls.push(format!(
                "reduce_primary_order:{}:{spawn_qty}",
                primary.client_order_id(),
            ));
        }

        fn binding_restore_primary_order_quantity(
            &mut self,
            order: &OrderAny,
            refused_before_submission: bool,
        ) {
            self.calls.push(format!(
                "restore_primary_order_quantity:{}:{refused_before_submission}",
                order.client_order_id(),
            ));
        }

        fn binding_rededuct_late_spawn_fill(&mut self, order: &OrderAny) {
            self.calls.push(format!(
                "rededuct_late_spawn_fill:{}",
                order.client_order_id(),
            ));
        }
    }

    impl ExecutionAlgorithmOrderBinding for FullPortableAlgorithm {
        fn binding_deny_order(&mut self, order: &OrderAny, reason: Ustr) -> anyhow::Result<()> {
            self.calls
                .push(format!("deny_order:{}:{reason}", order.client_order_id()));
            Ok(())
        }

        fn binding_modify_order(
            &mut self,
            order: &mut OrderAny,
            quantity: Option<Quantity>,
            price: Option<Price>,
            trigger_price: Option<Price>,
            client_id: Option<ClientId>,
        ) -> anyhow::Result<()> {
            self.calls.push(format!(
                "modify_order:{}:{}:{}:{}:{}",
                order.client_order_id(),
                quantity.unwrap(),
                price.unwrap(),
                trigger_price.unwrap(),
                client_id.unwrap(),
            ));
            Ok(())
        }

        fn binding_modify_order_in_place(
            &mut self,
            order: &mut OrderAny,
            quantity: Option<Quantity>,
            price: Option<Price>,
            trigger_price: Option<Price>,
        ) -> anyhow::Result<()> {
            self.calls.push(format!(
                "modify_order_in_place:{}:{}:{}:{}",
                order.client_order_id(),
                quantity.unwrap(),
                price.unwrap(),
                trigger_price.unwrap(),
            ));
            Ok(())
        }

        fn binding_cancel_order(
            &mut self,
            order: &mut OrderAny,
            client_id: Option<ClientId>,
        ) -> anyhow::Result<()> {
            self.calls.push(format!(
                "cancel_order:{}:{}",
                order.client_order_id(),
                client_id.unwrap(),
            ));
            Ok(())
        }
    }

    impl ExecutionAlgorithmSubscriptionBinding for FullPortableAlgorithm {
        fn binding_subscribe_to_strategy_events(&mut self, strategy_id: StrategyId) {
            self.calls
                .push(format!("subscribe_to_strategy_events:{strategy_id}"));
        }
    }

    impl ExecutionAlgorithmUnsubscribeBinding for FullPortableAlgorithm {
        fn binding_unsubscribe_all_strategy_events(&mut self) {
            self.calls
                .push("unsubscribe_all_strategy_events".to_string());
        }
    }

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
