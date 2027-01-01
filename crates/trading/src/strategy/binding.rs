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

//! Backend bindings for selected [`Strategy`](super::Strategy) facade methods.
//!
//! - **Native strategies**, which implement [`Strategy`](super::Strategy) and
//!   [`StrategyNative`](super::StrategyNative), use the provided implementations.
//! - **Strategies without a native core** implement the traits required by the facade methods they
//!   use. A binding can delegate to the same facade method on a native strategy.
//!
//! Method override semantics match across native and delegating strategies:
//!
//! - **Facade overrides**: Overriding a facade method applies only to direct calls to that method.
//! - **Internal and runtime operations**: Bulk cancellation, position closing, contingent order
//!   management, GTD expiry, startup cancellation, market exit, managed stop, and forced shutdown
//!   call the canonical binding or runtime implementations directly.
//! - **Author callbacks**: Bypassing facade overrides still invokes author callbacks when their
//!   lifecycle or event conditions hold (`on_market_exit` when an exit starts, `post_market_exit`
//!   when an exit finishes without cancellation or forced shutdown, and order or position hooks
//!   when framework maintenance admits the event).
//! - **Order limits**: Enforce order limits in the risk engine rather than in facade overrides.
//!
//! [`StrategyMarketExitBinding`] splits market exit and managed stop into steps. The facade calls
//! `on_market_exit` between them on the strategy that received the call. A binding must therefore
//! delegate each step to the same step on a native strategy, not to its `market_exit` or `stop`,
//! which would run the native strategy's hook. The native strategy finalizes the exit and receives
//! `post_market_exit`, so a binding that delegates must forward that hook.
//!
//! The canonical facade methods document operation semantics, errors, and panics.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "errors and panics are documented on the canonical facade methods"
)]

use nautilus_core::Params;
use nautilus_model::{
    enums::{OrderSide, PositionSide, TimeInForce},
    identifiers::{AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId},
    orders::OrderAny,
    position::Position,
    types::{Price, Quantity},
};
use ustr::Ustr;

#[doc(hidden)]
pub use super::api::{OrderApiBackend, PortfolioApiBackend};
use super::{BatchModifyOrder, ExitOrders, OrderApi, PortfolioApi, StopStep};

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyBinding implementation"
)]
pub trait StrategyBinding {
    fn binding_submit_order(
        &mut self,
        order: OrderAny,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>;

    fn binding_modify_order(
        &mut self,
        client_order_id: ClientOrderId,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyIdentityBinding implementation"
)]
pub trait StrategyIdentityBinding {
    fn binding_strategy_id(&self) -> Option<StrategyId>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyExternalOrderBinding implementation"
)]
pub trait StrategyExternalOrderBinding {
    fn binding_set_external_order_instrument_ids(
        &mut self,
        instrument_ids: Vec<InstrumentId>,
    ) -> anyhow::Result<()>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyOrderFactoryBinding implementation"
)]
pub trait StrategyOrderFactoryBinding {
    fn binding_order(&self) -> OrderApi<'_>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyPortfolioBinding implementation"
)]
pub trait StrategyPortfolioBinding {
    fn binding_portfolio(&self) -> PortfolioApi<'_>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyOrderListBinding implementation"
)]
pub trait StrategyOrderListBinding {
    fn binding_submit_order_list(
        &mut self,
        orders: Vec<OrderAny>,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyBatchModifyBinding implementation"
)]
pub trait StrategyBatchModifyBinding {
    fn binding_modify_orders(
        &mut self,
        updates: Vec<BatchModifyOrder>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyCancelBinding implementation"
)]
pub trait StrategyCancelBinding {
    fn binding_cancel_order(
        &mut self,
        client_order_id: ClientOrderId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>;

    fn binding_cancel_orders(
        &mut self,
        client_order_ids: Vec<ClientOrderId>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>;

    fn binding_cancel_all_orders(
        &mut self,
        instrument_id: InstrumentId,
        order_side: Option<OrderSide>,
        client_id: Option<ClientId>,
        strategy_only: bool,
        params: Option<Params>,
    ) -> anyhow::Result<()>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyPositionBinding implementation"
)]
pub trait StrategyPositionBinding {
    #[expect(
        clippy::too_many_arguments,
        reason = "matches the position closing signature"
    )]
    fn binding_close_position(
        &mut self,
        position: &Position,
        client_id: Option<ClientId>,
        tags: Option<Vec<Ustr>>,
        time_in_force: Option<TimeInForce>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        params: Option<Params>,
    ) -> anyhow::Result<()>;

    #[expect(
        clippy::too_many_arguments,
        reason = "matches the position closing signature"
    )]
    fn binding_close_all_positions(
        &mut self,
        instrument_id: InstrumentId,
        position_side: Option<PositionSide>,
        client_id: Option<ClientId>,
        tags: Option<Vec<Ustr>>,
        time_in_force: Option<TimeInForce>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        params: Option<Params>,
    ) -> anyhow::Result<()>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyQueryBinding implementation"
)]
pub trait StrategyQueryBinding {
    fn binding_query_account(
        &mut self,
        account_id: AccountId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>;

    fn binding_query_order(
        &mut self,
        order: &OrderAny,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyMarketExitBinding implementation"
)]
pub trait StrategyMarketExitBinding {
    fn binding_is_exiting(&self) -> bool;

    /// Starts a market exit and captures its order settings before `on_market_exit` runs.
    ///
    /// Returns `Ok(None)` if no exit starts.
    fn binding_begin_market_exit(&mut self) -> anyhow::Result<Option<ExitOrders>>;

    /// Continues the market exit after `on_market_exit` returns.
    fn binding_complete_market_exit(&mut self, orders: ExitOrders) -> anyhow::Result<()>;

    fn binding_cancel_market_exit(&mut self);

    fn binding_begin_stop(&mut self) -> StopStep;

    /// Resolves [`StopStep::ExitMarket`] with the market exit result.
    ///
    /// Returns whether the caller can stop the strategy.
    fn binding_complete_stop(&mut self, result: anyhow::Result<()>) -> bool;
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this Strategy method requires a StrategyGtdBinding implementation"
)]
pub trait StrategyGtdBinding {
    fn binding_cancel_gtd_expiry(&mut self, client_order_id: &ClientOrderId);
}

#[cfg(test)]
mod tests {
    use nautilus_common::{
        actor::{DataActor, binding::DataActorBinding},
        clock::ClockApi,
    };
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        enums::OrderType,
        events::order::spec::OrderFilledSpec,
        identifiers::ActorId,
        instruments::{Instrument, InstrumentAny, stubs::currency_pair_btcusdt},
        orders::OrderTestBuilder,
    };
    use rstest::rstest;

    use super::*;
    use crate::{
        ExecutionAlgorithm, nautilus_strategy,
        strategy::{Strategy, StrategyCore},
    };

    #[rstest]
    fn canonical_facades_require_only_binding_traits() {
        assert_binding_signatures::<NativeStrategy>();
        assert_binding_signatures::<PortableStrategy<'_>>();
    }

    #[rstest]
    fn test_core_free_strategy_forwards_modify_order() {
        let mut modified = None;

        let mut strategy = PortableStrategy {
            modified: &mut modified,
        };

        let (actor_id, now) = read_identity_and_time(&strategy);
        let order_id = ClientOrderId::from("ORDER-7");
        let quantity = Some(Quantity::from("2.75"));
        let price = Some(Price::from("101.50"));
        let trigger_price = Some(Price::from("98.25"));
        let client_id = Some(ClientId::from("ROUTE-2"));
        let params = Some(Params::new([("priority".to_string(), 7.into())].into()));

        strategy
            .modify_order(
                order_id,
                quantity,
                price,
                trigger_price,
                client_id,
                params.clone(),
            )
            .unwrap();

        assert_eq!(actor_id, ActorId::from("PORTABLE"));
        assert_eq!(now, UnixNanos::from(47));
        assert_eq!(
            modified,
            Some((order_id, quantity, price, trigger_price, client_id, params))
        );
    }

    macro_rules! test_forwarding {
        ($test:ident, $binding:ident {
            $($facade:ident => $method:ident(
                $($arg:ident: $arg_type:ty = $expected:expr),+ $(,)?
            ));+ $(;)?
        }) => {
            #[rstest]
            fn $test() {
                struct Probe(Vec<&'static str>);

                impl DataActor for Probe {}

                impl Strategy for Probe {}

                impl $binding for Probe {
                    $(
                        fn $method(&mut self, $($arg: $arg_type),+) -> anyhow::Result<()> {
                            $(assert_eq!($arg, $expected);)+
                            self.0.push(stringify!($method));
                            anyhow::bail!(concat!(stringify!($method), " refused"))
                        }
                    )+
                }

                let mut strategy = Probe(Vec::new());
                $(
                    let error = strategy.$facade($($expected),+).unwrap_err();
                    assert_eq!(error.to_string(), concat!(stringify!($method), " refused"));
                )+
                assert_eq!(strategy.0, [$(stringify!($method)),+]);
            }
        };
    }

    test_forwarding! {
        test_core_free_strategy_forwards_external_order_claims,
        StrategyExternalOrderBinding {
            set_external_order_instrument_ids => binding_set_external_order_instrument_ids(
                instrument_ids: Vec<InstrumentId> = vec![command_instrument(), "ETH/USDT.SIM".into()],
            );
        }
    }

    test_forwarding! {
        test_core_free_strategy_forwards_order_list,
        StrategyOrderListBinding {
            submit_order_list => binding_submit_order_list(
                orders: Vec<OrderAny> = vec![order("ORDER-1"), order("ORDER-2")],
                position_id: Option<PositionId> = Some(PositionId::from("POSITION-3")),
                client_id: Option<ClientId> = Some(command_client()),
                params: Option<Params> = Some(command_params()),
            );
        }
    }

    test_forwarding! {
        test_core_free_strategy_forwards_batch_modify,
        StrategyBatchModifyBinding {
            modify_orders => binding_modify_orders(
                updates: Vec<BatchModifyOrder> = vec![(
                    ClientOrderId::from("ORDER-1"),
                    Some(Quantity::from("2.75")),
                    Some(Price::from("101.50")),
                    Some(Price::from("98.25")),
                )],
                client_id: Option<ClientId> = Some(command_client()),
                params: Option<Params> = Some(command_params()),
            );
        }
    }

    test_forwarding! {
        test_core_free_strategy_forwards_cancels,
        StrategyCancelBinding {
            cancel_order => binding_cancel_order(
                client_order_id: ClientOrderId = ClientOrderId::from("ORDER-1"),
                client_id: Option<ClientId> = Some(command_client()),
                params: Option<Params> = Some(command_params()),
            );
            cancel_orders => binding_cancel_orders(
                client_order_ids: Vec<ClientOrderId> =
                    vec![ClientOrderId::from("ORDER-2"), ClientOrderId::from("ORDER-1")],
                client_id: Option<ClientId> = Some(command_client()),
                params: Option<Params> = Some(command_params()),
            );
            cancel_all_orders => binding_cancel_all_orders(
                instrument_id: InstrumentId = command_instrument(),
                order_side: Option<OrderSide> = Some(OrderSide::Sell),
                client_id: Option<ClientId> = Some(command_client()),
                strategy_only: bool = true,
                params: Option<Params> = Some(command_params()),
            );
        }
    }

    test_forwarding! {
        test_core_free_strategy_forwards_position_closes,
        StrategyPositionBinding {
            close_position => binding_close_position(
                position: &Position = &open_position(),
                client_id: Option<ClientId> = Some(command_client()),
                tags: Option<Vec<Ustr>> = Some(vec![Ustr::from("CLOSE")]),
                time_in_force: Option<TimeInForce> = Some(TimeInForce::Ioc),
                reduce_only: Option<bool> = Some(true),
                quote_quantity: Option<bool> = Some(false),
                params: Option<Params> = Some(command_params()),
            );
            close_all_positions => binding_close_all_positions(
                instrument_id: InstrumentId = command_instrument(),
                position_side: Option<PositionSide> = Some(PositionSide::Short),
                client_id: Option<ClientId> = Some(command_client()),
                tags: Option<Vec<Ustr>> = Some(vec![Ustr::from("CLOSE-ALL")]),
                time_in_force: Option<TimeInForce> = Some(TimeInForce::Fok),
                reduce_only: Option<bool> = Some(false),
                quote_quantity: Option<bool> = Some(true),
                params: Option<Params> = Some(command_params()),
            );
        }
    }

    test_forwarding! {
        test_core_free_strategy_forwards_queries,
        StrategyQueryBinding {
            query_account => binding_query_account(
                account_id: AccountId = AccountId::from("SIM-009"),
                client_id: Option<ClientId> = Some(command_client()),
                params: Option<Params> = Some(command_params()),
            );
            query_order => binding_query_order(
                queried: &OrderAny = &order("ORDER-1"),
                client_id: Option<ClientId> = Some(command_client()),
                params: Option<Params> = Some(command_params()),
            );
        }
    }

    fn command_instrument() -> InstrumentId {
        InstrumentId::from("BTC/USDT.SIM")
    }

    fn command_client() -> ClientId {
        ClientId::from("ROUTE-2")
    }

    fn command_params() -> Params {
        Params::new([("priority".to_string(), 7.into())].into())
    }

    fn order(client_order_id: &str) -> OrderAny {
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(command_instrument())
            .client_order_id(ClientOrderId::from(client_order_id))
            .quantity(Quantity::from("2.75"))
            .price(Price::from("101.50"))
            .build()
    }

    fn open_position() -> Position {
        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let fill = OrderFilledSpec::builder()
            .instrument_id(instrument.id())
            .position_id(PositionId::from("POSITION-4"))
            .build();
        Position::new(&instrument, fill)
    }

    fn read_identity_and_time<T: DataActor + DataActorBinding>(actor: &T) -> (ActorId, UnixNanos) {
        (actor.actor_id(), actor.clock().timestamp_ns())
    }

    fn assert_binding_signatures<T: Strategy + DataActorBinding + StrategyBinding>() {
        let _: fn(&T) -> ActorId = T::actor_id;
        let _: fn(&T) -> ActorId = T::binding_actor_id;
        let _: fn(&T) -> ClockApi<'_> = T::clock;
        let _: fn(&T) -> ClockApi<'_> = T::binding_clock;
        let _: SubmitOrder<T> = T::submit_order;
        let _: SubmitOrder<T> = T::binding_submit_order;
    }

    type SubmitOrder<T> = fn(
        &mut T,
        OrderAny,
        Option<PositionId>,
        Option<ClientId>,
        Option<Params>,
    ) -> anyhow::Result<()>;

    #[derive(Debug)]
    struct NativeStrategy {
        core: StrategyCore,
    }

    impl DataActor for NativeStrategy {}

    nautilus_strategy!(NativeStrategy);

    #[rstest]
    fn behavioral_roles_do_not_require_native_cores() {
        assert_strategy::<PortableStrategy<'_>>();
        assert_execution_algorithm::<PortableExecutionAlgorithm>();
    }

    fn assert_data_actor<T: DataActor>() {
        let _: fn(&mut T) -> anyhow::Result<()> = T::on_start;
    }

    fn assert_strategy<T: Strategy>() {
        assert_data_actor::<T>();
    }

    fn assert_execution_algorithm<T: ExecutionAlgorithm>() {
        assert_data_actor::<T>();
        let _: fn(&mut T, OrderAny) -> anyhow::Result<()> = T::on_order;
    }

    type ModifyOrderArgs = (
        ClientOrderId,
        Option<Quantity>,
        Option<Price>,
        Option<Price>,
        Option<ClientId>,
        Option<Params>,
    );

    struct PortableStrategy<'a> {
        modified: &'a mut Option<ModifyOrderArgs>,
    }

    impl DataActor for PortableStrategy<'_> {}

    impl DataActorBinding for PortableStrategy<'_> {
        fn binding_actor_id(&self) -> ActorId {
            ActorId::from("PORTABLE")
        }

        fn binding_clock(&self) -> ClockApi<'_> {
            ClockApi::from_handlers(
                || UnixNanos::from(47),
                |_, _, _, _| unreachable!(),
                |_, _, _, _, _, _, _| unreachable!(),
                Vec::new,
                || 0,
                |_| false,
                |_| None,
                |_| {},
                || {},
            )
        }
    }

    impl Strategy for PortableStrategy<'_> {}

    impl StrategyBinding for PortableStrategy<'_> {
        fn binding_submit_order(
            &mut self,
            _order: OrderAny,
            _position_id: Option<PositionId>,
            _client_id: Option<ClientId>,
            _params: Option<Params>,
        ) -> anyhow::Result<()> {
            unreachable!()
        }

        fn binding_modify_order(
            &mut self,
            client_order_id: ClientOrderId,
            quantity: Option<Quantity>,
            price: Option<Price>,
            trigger_price: Option<Price>,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) -> anyhow::Result<()> {
            *self.modified = Some((
                client_order_id,
                quantity,
                price,
                trigger_price,
                client_id,
                params,
            ));
            Ok(())
        }
    }

    #[derive(Debug)]
    struct PortableExecutionAlgorithm;

    impl DataActor for PortableExecutionAlgorithm {}

    impl ExecutionAlgorithm for PortableExecutionAlgorithm {
        fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
            Ok(())
        }
    }
}
