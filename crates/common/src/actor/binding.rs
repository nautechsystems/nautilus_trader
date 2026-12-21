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

//! Backend bindings for selected [`DataActor`](super::DataActor) facade methods.
//!
//! [`DataActorBinding`] supplies actor identity and clock access while author code uses
//! `self.actor_id()` and `self.clock()`. Its blanket implementation for [`DataActorNative`]
//! delegates to the native core. [`DataActorQuoteBinding`] backs
//! [`DataActor::subscribe_quotes`] and registers quote handlers for the concrete native actor type.
//! Authors without a native core can supply their own bindings.
//!
//! The canonical facade methods document operation semantics, errors, and panics.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "errors and panics are documented on the canonical facade methods"
)]

use std::fmt::Debug;

use nautilus_core::Params;
use nautilus_model::{
    data::QuoteTick,
    identifiers::{ActorId, ClientId},
};

use super::{DataActor, DataActorCore, DataActorNative, data_actor::deliver_actor};
use crate::{clock::ClockApi, messages::data::IntoInstrumentIds, msgbus::TypedHandler};

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorBinding implementation"
)]
pub trait DataActorBinding {
    fn binding_actor_id(&self) -> ActorId;

    fn binding_clock(&self) -> ClockApi<'_>;
}

impl<T> DataActorBinding for T
where
    T: DataActorNative,
{
    fn binding_actor_id(&self) -> ActorId {
        self.core().actor_id()
    }

    fn binding_clock(&self) -> ClockApi<'_> {
        self.core().clock_api()
    }
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorQuoteBinding implementation"
)]
pub trait DataActorQuoteBinding {
    fn binding_subscribe_quotes(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    );
}

impl<T> DataActorQuoteBinding for T
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    fn binding_subscribe_quotes(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) {
        subscribe_quotes_native::<T>(self.core_mut(), instrument_ids, client_id, params);
    }
}

/// Installs a native quote subscription using the actor core.
///
/// Delivers quotes through [`DataActor::handle_quote`] on the actor of type `T` registered
/// under the core's actor ID.
///
/// # Panics
///
/// Panics if the core is unregistered with a trader, a runtime borrow conflicts, or the
/// request fails the native validation documented by [`DataActor::subscribe_quotes`].
#[doc(hidden)]
pub fn subscribe_quotes_native<T>(
    core: &mut DataActorCore,
    instrument_ids: impl IntoInstrumentIds,
    client_id: Option<ClientId>,
    params: Option<Params>,
) where
    T: DataActor + DataActorNative + Debug + 'static,
{
    let actor_id = core.actor_id().inner();
    let handler = TypedHandler::from(move |quote: &QuoteTick| {
        deliver_actor(actor_id, quote, "quote", T::handle_quote);
    });

    core.subscribe_quotes(handler, instrument_ids, client_id, params)
        .expect("invalid quote subscription identifier list or parameters");
}

#[cfg(test)]
mod tests {
    use nautilus_model::identifiers::InstrumentId;
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn actor_behavior_requires_no_native_core() {
        assert_data_actor::<PortableActor<'_>>();
    }

    #[rstest]
    fn test_native_identity_and_clock_require_only_native_core() {
        assert_native_binding::<DataActorCore>();
    }

    #[rstest]
    fn test_core_free_actor_forwards_subscribe_quotes() {
        let mut subscribed = None;

        let mut actor = PortableActor {
            subscribed: &mut subscribed,
        };

        let ids = [
            InstrumentId::from("ETH/USDT.SIM"),
            InstrumentId::from("BTC/USDT.SIM"),
        ];

        let client_id = Some(ClientId::from("QUOTE-ROUTE-7"));
        let params = Some(Params::new([("route".to_string(), 59.into())].into()));

        let () = actor.subscribe_quotes(ids, client_id, params.clone());

        assert_eq!(subscribed, Some((ids.to_vec(), client_id, params)));
    }

    fn assert_data_actor<T: DataActor>() {
        let _: fn(&mut T) -> anyhow::Result<()> = T::on_start;
    }

    fn assert_native_binding<T: DataActorNative>() {
        let _: fn(&T) -> ActorId = T::binding_actor_id;
        let _: fn(&T) -> ClockApi<'_> = T::binding_clock;
    }

    type SubscribeQuotesArgs = (Vec<InstrumentId>, Option<ClientId>, Option<Params>);

    struct PortableActor<'a> {
        subscribed: &'a mut Option<SubscribeQuotesArgs>,
    }

    impl DataActor for PortableActor<'_> {}

    impl DataActorQuoteBinding for PortableActor<'_> {
        fn binding_subscribe_quotes(
            &mut self,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let ids = instrument_ids.into_instrument_ids().unwrap();
            *self.subscribed = Some((ids, client_id, params));
        }
    }
}
