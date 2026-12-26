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

//! Backend bindings for selected [`Strategy`](super::Strategy) facade methods.
//!
//! [`StrategyBinding`] supplies the backing for `self.submit_order(...)` and
//! `self.modify_order(...)`. The blanket implementation for types implementing
//! [`Strategy`](super::Strategy) and [`StrategyNative`](super::StrategyNative) uses native
//! submission and modification. Authors without a native core can supply their own binding.
//!
//! The canonical facade methods document operation semantics, errors, and panics.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "errors and panics are documented on the canonical facade methods"
)]

use nautilus_core::Params;
use nautilus_model::{
    identifiers::{ClientId, ClientOrderId, PositionId},
    orders::OrderAny,
    types::{Price, Quantity},
};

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

#[cfg(test)]
mod tests {
    use nautilus_common::{
        actor::{DataActor, binding::DataActorBinding},
        clock::ClockApi,
    };
    use nautilus_core::UnixNanos;
    use nautilus_model::identifiers::ActorId;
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
