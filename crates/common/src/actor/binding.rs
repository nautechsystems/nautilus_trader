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

//! Backend bindings for identity, configuration, clock, cache, system control, publishing,
//! synthetics, subscriptions, and requests in [`DataActor`](super::DataActor).
//!
//! - **Native actors** use the provided implementations.
//! - **Actors without a native core** implement the traits required by the facade methods they use.
//! - **Native wrappers** can call `subscribe_*_native` on a core (or
//!   [`subscribe_component_state_native`] on the actor) to install handlers for the concrete
//!   registered actor type.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "the facade and core methods describe native errors and panics"
)]

use std::{fmt::Debug, num::NonZeroUsize};

use jiff::Timestamp;
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_model::{
    data::{
        CustomData, DataType,
        option_chain::{OptionChainLegSource, OptionChainReference, OptionChainSlice, StrikeRange},
    },
    enums::BookType,
    identifiers::{ActorId, ClientId, ComponentId, OptionSeriesId, TraderId, Venue},
    instruments::SyntheticInstrument,
};
#[cfg(feature = "defi")]
use nautilus_model::{defi::Blockchain, identifiers::InstrumentId};

#[doc(hidden)]
pub use super::data_actor::subscribe_component_state_native;
use super::{
    DataActor, DataActorConfig, DataActorCore, DataActorNative, data_actor::deliver_actor,
};
#[doc(hidden)]
pub use crate::cache::CacheApiBackend;
#[cfg(feature = "defi")]
use crate::defi::switchboard::{
    get_defi_blocks_topic, get_defi_collect_topic, get_defi_flash_topic, get_defi_liquidity_topic,
    get_defi_pool_swaps_topic, get_defi_pool_topic,
};
use crate::{
    cache::CacheApi,
    clock::ClockApi,
    messages::{
        data::{IntoBarTypes, IntoInstrumentIds},
        system::{QueueStateChanged, SocketStateChanged},
    },
    msgbus::{
        ShareableMessageHandler, TypedHandler,
        switchboard::{get_instruments_pattern, get_option_chain_topic},
    },
    runner::SystemChannel,
    signal::Signal,
};

macro_rules! actor_callback {
    ($core:expr, $route:literal, $handle:path) => {{
        let actor_id = $core.actor_id().inner();
        move |event| deliver_actor(actor_id, event, $route, $handle)
    }};
}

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
    message = "this DataActor method requires a DataActorIdentityBinding implementation"
)]
pub trait DataActorIdentityBinding {
    fn binding_trader_id(&self) -> Option<TraderId>;

    fn binding_is_registered(&self) -> bool;
}

impl<T> DataActorIdentityBinding for T
where
    T: DataActorNative + ?Sized,
{
    fn binding_trader_id(&self) -> Option<TraderId> {
        self.core().trader_id()
    }

    fn binding_is_registered(&self) -> bool {
        self.core().is_registered()
    }
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorConfigBinding implementation"
)]
pub trait DataActorConfigBinding {
    fn binding_config(&self) -> &DataActorConfig;
}

impl<T> DataActorConfigBinding for T
where
    T: DataActorNative + ?Sized,
{
    fn binding_config(&self) -> &DataActorConfig {
        &self.core().config
    }
}

/// Backend binding for [`DataActor::cache`].
///
/// External core-free bindings can construct a standalone [`CacheApi`] via
/// [`CacheApi::from_backend`] with a [`CacheApiBackend`] implementation, or delegate to a native
/// actor's [`DataActor::cache`].
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorCacheBinding implementation"
)]
pub trait DataActorCacheBinding {
    fn binding_cache(&self) -> CacheApi<'_>;
}

impl<T> DataActorCacheBinding for T
where
    T: DataActorNative + ?Sized,
{
    fn binding_cache(&self) -> CacheApi<'_> {
        self.core().cache_api()
    }
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorSystemBinding implementation"
)]
pub trait DataActorSystemBinding {
    fn binding_shutdown_system(&self, reason: Option<String>);
}

impl<T> DataActorSystemBinding for T
where
    T: DataActorNative + ?Sized,
{
    fn binding_shutdown_system(&self, reason: Option<String>) {
        self.core().shutdown_system(reason);
    }
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorPublishBinding implementation"
)]
pub trait DataActorPublishBinding {
    fn binding_publish_data(&self, data_type: &DataType, data: &CustomData);

    fn binding_publish_signal(&self, name: &str, value: String, ts_event: UnixNanos);
}

impl<T> DataActorPublishBinding for T
where
    T: DataActorNative + ?Sized,
{
    fn binding_publish_data(&self, data_type: &DataType, data: &CustomData) {
        self.core().publish_data(data_type, data);
    }

    fn binding_publish_signal(&self, name: &str, value: String, ts_event: UnixNanos) {
        self.core().publish_signal(name, value, ts_event);
    }
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorSyntheticBinding implementation"
)]
pub trait DataActorSyntheticBinding {
    fn binding_add_synthetic(&self, synthetic: SyntheticInstrument) -> anyhow::Result<()>;

    fn binding_update_synthetic(&self, synthetic: SyntheticInstrument) -> anyhow::Result<()>;
}

impl<T> DataActorSyntheticBinding for T
where
    T: DataActorNative + ?Sized,
{
    fn binding_add_synthetic(&self, synthetic: SyntheticInstrument) -> anyhow::Result<()> {
        self.core().add_synthetic(synthetic)
    }

    fn binding_update_synthetic(&self, synthetic: SyntheticInstrument) -> anyhow::Result<()> {
        self.core().update_synthetic(synthetic)
    }
}

#[cfg(feature = "live")]
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorSocketReconnectBinding implementation"
)]
pub trait DataActorSocketReconnectBinding {
    fn binding_reconnect_socket(&self, client_id: ClientId, endpoint: &str) -> anyhow::Result<()>;
}

#[cfg(feature = "live")]
impl<T> DataActorSocketReconnectBinding for T
where
    T: DataActorNative + ?Sized,
{
    fn binding_reconnect_socket(&self, client_id: ClientId, endpoint: &str) -> anyhow::Result<()> {
        DataActorCore::reconnect_socket(self.core(), client_id, endpoint)
    }
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorSignalBinding implementation"
)]
pub trait DataActorSignalBinding {
    fn binding_subscribe_signal(&mut self, name: &str, priority: Option<u32>);

    fn binding_unsubscribe_signal(&mut self, name: &str);
}

impl<T> DataActorSignalBinding for T
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    fn binding_subscribe_signal(&mut self, name: &str, priority: Option<u32>) {
        subscribe_signal_native::<Self>(self.core_mut(), name, priority);
    }

    fn binding_unsubscribe_signal(&mut self, name: &str) {
        DataActorCore::unsubscribe_signal(self.core_mut(), name);
    }
}

/// Installs a native signal subscription using the actor core.
///
/// Delivers signals to the registered actor `T` under the core's actor ID via
/// [`DataActor::handle_signal`] on native delivery (or its queued delivery override).
///
/// # Panics
///
/// Panics if the core is unregistered with a trader.
#[doc(hidden)]
pub fn subscribe_signal_native<T>(core: &mut DataActorCore, name: &str, priority: Option<u32>)
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    let actor_id = core.actor_id().inner();

    // Signals are published as `CustomData` wrapping a `Signal`; downcast
    // the inner value so subscribers receive the typed `Signal` in `on_signal`.
    let handler = ShareableMessageHandler::from_typed(move |data: &CustomData| {
        if let Some(signal) = data.data.as_any().downcast_ref::<Signal>() {
            deliver_actor(actor_id, signal, "signal", T::handle_signal);
        }
    });

    DataActorCore::subscribe_signal(core, handler, name, priority);
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorComponentStateBinding implementation"
)]
pub trait DataActorComponentStateBinding {
    fn binding_subscribe_component_state(
        &mut self,
        component_id: Option<ComponentId>,
        priority: Option<u32>,
    );

    fn binding_unsubscribe_component_state(&mut self, component_id: Option<ComponentId>);
}

impl<T> DataActorComponentStateBinding for T
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    fn binding_subscribe_component_state(
        &mut self,
        component_id: Option<ComponentId>,
        priority: Option<u32>,
    ) {
        subscribe_component_state_native(self, component_id, priority);
    }

    fn binding_unsubscribe_component_state(&mut self, component_id: Option<ComponentId>) {
        DataActorCore::unsubscribe_component_state(self.core_mut(), component_id);
    }
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorQueueStateBinding implementation"
)]
pub trait DataActorQueueStateBinding {
    fn binding_subscribe_queue_state(
        &mut self,
        channel: Option<SystemChannel>,
        priority: Option<u32>,
    );

    fn binding_unsubscribe_queue_state(&mut self, channel: Option<SystemChannel>);
}

impl<T> DataActorQueueStateBinding for T
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    fn binding_subscribe_queue_state(
        &mut self,
        channel: Option<SystemChannel>,
        priority: Option<u32>,
    ) {
        subscribe_queue_state_native::<Self>(self.core_mut(), channel, priority);
    }

    fn binding_unsubscribe_queue_state(&mut self, channel: Option<SystemChannel>) {
        DataActorCore::unsubscribe_queue_state(self.core_mut(), channel);
    }
}

/// Installs a native queue state subscription using the actor core.
///
/// Delivers events to the registered actor `T` under the core's actor ID via
/// [`DataActor::handle_queue_state`] on native delivery (or its queued delivery override).
///
/// # Panics
///
/// Panics if the core is unregistered with a trader.
#[doc(hidden)]
pub fn subscribe_queue_state_native<T>(
    core: &mut DataActorCore,
    channel: Option<SystemChannel>,
    priority: Option<u32>,
) where
    T: DataActor + DataActorNative + Debug + 'static,
{
    let actor_id = core.actor_id().inner();
    let handler = ShareableMessageHandler::from_typed(move |event: &QueueStateChanged| {
        deliver_actor(actor_id, event, "queue state change", T::handle_queue_state);
    });

    DataActorCore::subscribe_queue_state(core, handler, channel, priority);
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorSocketStateBinding implementation"
)]
pub trait DataActorSocketStateBinding {
    fn binding_subscribe_socket_state(
        &mut self,
        client_id: Option<ClientId>,
        endpoint: Option<&str>,
        priority: Option<u32>,
    );

    fn binding_unsubscribe_socket_state(
        &mut self,
        client_id: Option<ClientId>,
        endpoint: Option<&str>,
    );
}

impl<T> DataActorSocketStateBinding for T
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    fn binding_subscribe_socket_state(
        &mut self,
        client_id: Option<ClientId>,
        endpoint: Option<&str>,
        priority: Option<u32>,
    ) {
        subscribe_socket_state_native::<Self>(self.core_mut(), client_id, endpoint, priority);
    }

    fn binding_unsubscribe_socket_state(
        &mut self,
        client_id: Option<ClientId>,
        endpoint: Option<&str>,
    ) {
        DataActorCore::unsubscribe_socket_state(self.core_mut(), client_id, endpoint);
    }
}

/// Installs a native socket state subscription using the actor core.
///
/// Delivers events to the registered actor `T` under the core's actor ID via
/// [`DataActor::handle_socket_state`] on native delivery (or its queued delivery override).
///
/// # Panics
///
/// Panics if the core is unregistered with a trader.
#[doc(hidden)]
pub fn subscribe_socket_state_native<T>(
    core: &mut DataActorCore,
    client_id: Option<ClientId>,
    endpoint: Option<&str>,
    priority: Option<u32>,
) where
    T: DataActor + DataActorNative + Debug + 'static,
{
    let actor_id = core.actor_id().inner();

    let handler = ShareableMessageHandler::from_typed(move |event: &SocketStateChanged| {
        deliver_actor(
            actor_id,
            event,
            "socket state change",
            T::handle_socket_state,
        );
    });

    DataActorCore::subscribe_socket_state(core, handler, client_id, endpoint, priority);
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorRequestBinding implementation"
)]
pub trait DataActorRequestBinding {
    fn binding_request_data(
        &mut self,
        data_type: DataType,
        client_id: ClientId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>;

    fn binding_request_instrument(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>;

    fn binding_request_instruments(
        &mut self,
        venue: Option<Venue>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>;

    fn binding_request_book_snapshot(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>;

    fn binding_request_book_deltas(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>;

    #[expect(
        clippy::too_many_arguments,
        reason = "matches the book depth request signature"
    )]
    fn binding_request_book_depth(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>;

    fn binding_request_quotes(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>;

    fn binding_request_trades(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>;

    fn binding_request_bars(
        &mut self,
        bar_types: impl IntoBarTypes,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>;

    fn binding_request_funding_rates(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4>;
}

impl<T> DataActorRequestBinding for T
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    fn binding_request_data(
        &mut self,
        data_type: DataType,
        client_id: ClientId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4> {
        let handler = self.response_handler();

        DataActorCore::request_data(
            self.core_mut(),
            data_type,
            client_id,
            start,
            end,
            limit,
            params,
            handler,
        )
    }

    fn binding_request_instrument(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4> {
        let handler = self.response_handler();

        DataActorCore::request_instrument(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            client_id,
            params,
            handler,
        )
    }

    fn binding_request_instruments(
        &mut self,
        venue: Option<Venue>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4> {
        let handler = self.response_handler();

        DataActorCore::request_instruments(
            self.core_mut(),
            venue,
            start,
            end,
            client_id,
            params,
            handler,
        )
    }

    fn binding_request_book_snapshot(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4> {
        let handler = self.response_handler();

        DataActorCore::request_book_snapshot(
            self.core_mut(),
            instrument_ids,
            depth,
            client_id,
            params,
            handler,
        )
    }

    fn binding_request_book_deltas(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4> {
        let handler = self.response_handler();

        DataActorCore::request_book_deltas(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            params,
            handler,
        )
    }

    fn binding_request_book_depth(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        depth: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4> {
        let handler = self.response_handler();

        DataActorCore::request_book_depth(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            limit,
            depth,
            client_id,
            params,
            handler,
        )
    }

    fn binding_request_quotes(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4> {
        let handler = self.response_handler();

        DataActorCore::request_quotes(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            params,
            handler,
        )
    }

    fn binding_request_trades(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4> {
        let handler = self.response_handler();

        DataActorCore::request_trades(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            params,
            handler,
        )
    }

    fn binding_request_bars(
        &mut self,
        bar_types: impl IntoBarTypes,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4> {
        let handler = self.response_handler();

        DataActorCore::request_bars(
            self.core_mut(),
            bar_types,
            start,
            end,
            limit,
            client_id,
            params,
            handler,
        )
    }

    fn binding_request_funding_rates(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<UUID4> {
        let handler = self.response_handler();

        DataActorCore::request_funding_rates(
            self.core_mut(),
            instrument_ids,
            start,
            end,
            limit,
            client_id,
            params,
            handler,
        )
    }
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorRequestGroupBinding implementation"
)]
pub trait DataActorRequestGroupBinding {
    fn binding_request_group(
        &mut self,
        request_ids: Vec<UUID4>,
        request_id: Option<UUID4>,
    ) -> anyhow::Result<UUID4>;
}

impl<T> DataActorRequestGroupBinding for T
where
    T: DataActor + DataActorNative + ?Sized,
{
    fn binding_request_group(
        &mut self,
        request_ids: Vec<UUID4>,
        request_id: Option<UUID4>,
    ) -> anyhow::Result<UUID4> {
        self.core().check_registered();
        let id = self
            .core()
            .register_request_group(request_ids, request_id, None)?;
        self.drain_request_groups();
        Ok(id)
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
    core.subscribe_quotes(
        TypedHandler::from(actor_callback!(core, "quote", T::handle_quote)),
        instrument_ids,
        client_id,
        params,
    )
    .expect("invalid quote subscription identifier list or parameters");
}

macro_rules! stream_binding {
    (
        $binding:ident {
            $(#[$attr:meta])?
            fn $subscribe:ident, $native:ident<$actor:ident>(
                $subscribe_core:ident, $($arg:ident: $arg_type:ty),+ $(,)?
            ) $(-> $output:ty)? $subscribe_body:block

            fn $unsubscribe:ident(
                $unsubscribe_core:ident, $($key:ident: $key_type:ty),+ $(,)?
            ) $unsubscribe_body:block
        }
    ) => {
        #[doc(hidden)]
        pub trait $binding {
            $(#[$attr])?
            fn $subscribe(&mut self, $($arg: $arg_type),+) $(-> $output)?;

            fn $unsubscribe(&mut self, $($key: $key_type),+);
        }

        impl<$actor> $binding for $actor
        where
            $actor: DataActor + DataActorNative + Debug + 'static,
        {
            fn $subscribe(&mut self, $($arg: $arg_type),+) $(-> $output)? {
                $native::<Self>(self.core_mut(), $($arg),+)
            }

            fn $unsubscribe(&mut self, $($key: $key_type),+) {
                let $unsubscribe_core = self.core_mut();
                $unsubscribe_body
            }
        }

        #[doc(hidden)]
        $(#[$attr])?
        pub fn $native<$actor>(
            $subscribe_core: &mut DataActorCore,
            $($arg: $arg_type),+
        ) $(-> $output)?
        where
            $actor: DataActor + DataActorNative + Debug + 'static,
        $subscribe_body
    };
}

#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this DataActor method requires a DataActorQuoteUnsubscribeBinding implementation"
)]
pub trait DataActorQuoteUnsubscribeBinding {
    fn binding_unsubscribe_quotes(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    );
}

impl<T> DataActorQuoteUnsubscribeBinding for T
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    fn binding_unsubscribe_quotes(
        &mut self,
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) {
        self.core_mut()
            .unsubscribe_quotes(instrument_ids, client_id, params)
            .expect("invalid quote subscription identifier list");
    }
}

stream_binding! {
    DataActorTradeBinding {
        fn binding_subscribe_trades, subscribe_trades_native<T>(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.subscribe_trades(
                TypedHandler::from(actor_callback!(core, "trade", T::handle_trade)),
                instrument_ids,
                client_id,
                params,
            )
            .expect("invalid trade subscription identifier list");
        }

        fn binding_unsubscribe_trades(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_trades(instrument_ids, client_id, params)
                .expect("invalid trade subscription identifier list");
        }
    }
}

stream_binding! {
    DataActorBarBinding {
        fn binding_subscribe_bars, subscribe_bars_native<T>(
            core,
            bar_types: impl IntoBarTypes,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let handler = core.bar_subscription_handler::<T>();
            core.subscribe_bars(handler, bar_types, client_id, params)
                .expect("invalid bar subscription type list or parameters");
        }

        fn binding_unsubscribe_bars(
            core,
            bar_types: impl IntoBarTypes,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_bars(bar_types, client_id, params)
                .expect("invalid bar subscription type list");
        }
    }
}

stream_binding! {
    DataActorBookDeltaBinding {
        fn binding_subscribe_book_deltas, subscribe_book_deltas_native<T>(
            core,
            instrument_ids: impl IntoInstrumentIds,
            book_type: BookType,
            depth: Option<NonZeroUsize>,
            client_id: Option<ClientId>,
            managed: bool,
            params: Option<Params>,
        ) {
            let handler =
                TypedHandler::from(actor_callback!(core, "book deltas", T::handle_book_deltas));

            core.subscribe_book_deltas(
                handler,
                instrument_ids,
                book_type,
                depth,
                client_id,
                managed,
                params,
            )
            .expect("invalid instrument subscription identifier list");
        }

        fn binding_unsubscribe_book_deltas(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_book_deltas(instrument_ids, client_id, params)
                .expect("invalid instrument subscription identifier list");
        }
    }
}

stream_binding! {
    DataActorBookDepthBinding {
        fn binding_subscribe_book_depth, subscribe_book_depth_native<T>(
            core,
            instrument_ids: impl IntoInstrumentIds,
            book_type: BookType,
            depth: Option<NonZeroUsize>,
            client_id: Option<ClientId>,
            managed: bool,
            params: Option<Params>,
        ) {
            let handler =
                TypedHandler::from(actor_callback!(core, "book depth", T::handle_book_depth));

            core.subscribe_book_depth(
                handler,
                instrument_ids,
                book_type,
                depth,
                client_id,
                managed,
                params,
            )
            .expect("invalid instrument subscription identifier list");
        }

        fn binding_unsubscribe_book_depth(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_book_depth(instrument_ids, client_id, params)
                .expect("invalid instrument subscription identifier list");
        }
    }
}

stream_binding! {
    DataActorBookIntervalBinding {
        fn binding_subscribe_book_at_interval, subscribe_book_at_interval_native<T>(
            core,
            instrument_ids: impl IntoInstrumentIds,
            book_type: BookType,
            depth: Option<NonZeroUsize>,
            interval_ms: NonZeroUsize,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let handler = TypedHandler::from(actor_callback!(core, "book", T::handle_book));

            core.subscribe_book_at_interval(
                handler,
                instrument_ids,
                book_type,
                depth,
                interval_ms,
                client_id,
                params,
            )
            .expect("invalid instrument subscription identifier list");
        }

        fn binding_unsubscribe_book_at_interval(
            core,
            instrument_ids: impl IntoInstrumentIds,
            interval_ms: NonZeroUsize,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_book_at_interval(instrument_ids, interval_ms, client_id, params)
                .expect("invalid instrument subscription identifier list");
        }
    }
}

stream_binding! {
    DataActorInstrumentsBinding {
        fn binding_subscribe_instruments, subscribe_instruments_native<T>(
            core,
            venue: Venue,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let pattern = get_instruments_pattern(venue);
            let handler =
                TypedHandler::from(actor_callback!(core, "instruments", T::handle_instrument));

            core.subscribe_instruments(pattern, handler, venue, client_id, params);
        }

        fn binding_unsubscribe_instruments(
            core,
            venue: Venue,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_instruments(venue, client_id, params);
        }
    }
}

stream_binding! {
    DataActorInstrumentBinding {
        fn binding_subscribe_instrument, subscribe_instrument_native<T>(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let handler =
                TypedHandler::from(actor_callback!(core, "instrument", T::handle_instrument));

            core.subscribe_instrument(handler, instrument_ids, client_id, params)
            .expect("invalid instrument subscription identifier list");
        }

        fn binding_unsubscribe_instrument(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_instrument(instrument_ids, client_id, params)
                .expect("invalid instrument subscription identifier list");
        }
    }
}

stream_binding! {
    DataActorMarkPriceBinding {
        fn binding_subscribe_mark_prices, subscribe_mark_prices_native<T>(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let handler =
                TypedHandler::from(actor_callback!(core, "mark price", T::handle_mark_price));

            core.subscribe_mark_prices(handler, instrument_ids, client_id, params)
            .expect("invalid instrument subscription identifier list");
        }

        fn binding_unsubscribe_mark_prices(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_mark_prices(instrument_ids, client_id, params)
                .expect("invalid instrument subscription identifier list");
        }
    }
}

stream_binding! {
    DataActorIndexPriceBinding {
        fn binding_subscribe_index_prices, subscribe_index_prices_native<T>(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let handler =
                TypedHandler::from(actor_callback!(core, "index price", T::handle_index_price));

            core.subscribe_index_prices(handler, instrument_ids, client_id, params)
            .expect("invalid instrument subscription identifier list");
        }

        fn binding_unsubscribe_index_prices(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_index_prices(instrument_ids, client_id, params)
                .expect("invalid instrument subscription identifier list");
        }
    }
}

stream_binding! {
    DataActorFundingRateBinding {
        fn binding_subscribe_funding_rates, subscribe_funding_rates_native<T>(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let handler =
                TypedHandler::from(actor_callback!(core, "funding rate", T::handle_funding_rate));

            core.subscribe_funding_rates(handler, instrument_ids, client_id, params)
            .expect("invalid instrument subscription identifier list");
        }

        fn binding_unsubscribe_funding_rates(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_funding_rates(instrument_ids, client_id, params)
            .expect("invalid instrument subscription identifier list");
        }
    }
}

stream_binding! {
    DataActorInstrumentStatusBinding {
        fn binding_subscribe_instrument_status, subscribe_instrument_status_native<T>(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let handler =
                ShareableMessageHandler::from_typed(actor_callback!(
                    core,
                    "instrument status",
                    T::handle_instrument_status
                ));

            core.subscribe_instrument_status(handler, instrument_ids, client_id, params)
            .expect("invalid instrument subscription identifier list");
        }

        fn binding_unsubscribe_instrument_status(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_instrument_status(instrument_ids, client_id, params)
            .expect("invalid instrument subscription identifier list");
        }
    }
}

stream_binding! {
    DataActorInstrumentCloseBinding {
        fn binding_subscribe_instrument_close, subscribe_instrument_close_native<T>(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let handler =
                ShareableMessageHandler::from_typed(actor_callback!(
                    core,
                    "instrument close",
                    T::handle_instrument_close
                ));

            core.subscribe_instrument_close(handler, instrument_ids, client_id, params)
            .expect("invalid instrument subscription identifier list");
        }

        fn binding_unsubscribe_instrument_close(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_instrument_close(instrument_ids, client_id, params)
            .expect("invalid instrument subscription identifier list");
        }
    }
}

stream_binding! {
    DataActorOptionGreeksBinding {
        fn binding_subscribe_option_greeks, subscribe_option_greeks_native<T>(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let handler =
                TypedHandler::from(actor_callback!(
                    core,
                    "option greeks",
                    T::handle_option_greeks
                ));

            core.subscribe_option_greeks(handler, instrument_ids, client_id, params)
            .expect("invalid instrument subscription identifier list");
        }

        fn binding_unsubscribe_option_greeks(
            core,
            instrument_ids: impl IntoInstrumentIds,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_option_greeks(instrument_ids, client_id, params)
            .expect("invalid instrument subscription identifier list");
        }
    }
}

stream_binding! {
    DataActorOptionChainBinding {
        #[expect(
            clippy::too_many_arguments,
            reason = "matches the option chain subscription signature"
        )]
        fn binding_subscribe_option_chain, subscribe_option_chain_native<T>(
            core,
            series_id: OptionSeriesId,
            strike_range: StrikeRange,
            snapshot_interval_ms: Option<u64>,
            client_id: Option<ClientId>,
            leg_source: OptionChainLegSource,
            atm_reference: Option<OptionChainReference>,
            params: Option<Params>,
        ) -> anyhow::Result<()> {
            let actor_id = core.actor_id().inner();
            let topic = get_option_chain_topic(series_id);

            let handler = TypedHandler::from_with_id(
                format!("OptionChainActor({actor_id},{series_id})"),
                move |slice: &OptionChainSlice| {
                    deliver_actor(actor_id, slice, "option chain", T::handle_option_chain);
                },
            );

            core.subscribe_option_chain(
                topic,
                handler,
                series_id,
                strike_range,
                snapshot_interval_ms,
                client_id,
                leg_source,
                atm_reference,
                params,
            )
        }

        fn binding_unsubscribe_option_chain(
            core,
            series_id: OptionSeriesId,
            client_id: Option<ClientId>,
        ) {
            core.unsubscribe_option_chain(series_id, client_id);
        }
    }
}

stream_binding! {
    DataActorCustomDataBinding {
        fn binding_subscribe_data, subscribe_data_native<T>(
            core,
            data_type: DataType,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let handler =
                ShareableMessageHandler::from_typed(actor_callback!(core, "data", T::handle_data));

            core.subscribe_data(handler, data_type, client_id, params);
        }

        fn binding_unsubscribe_data(
            core,
            data_type: DataType,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_data(data_type, client_id, params);
        }
    }
}

#[cfg(feature = "defi")]
stream_binding! {
    DataActorBlockBinding {
        fn binding_subscribe_blocks, subscribe_blocks_native<T>(
            core,
            chain: Blockchain,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let topic = get_defi_blocks_topic(chain);
            let handler = TypedHandler::from(actor_callback!(core, "block", T::handle_block));

            core.subscribe_blocks(topic, handler, chain, client_id, params);
        }

        fn binding_unsubscribe_blocks(
            core,
            chain: Blockchain,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_blocks(chain, client_id, params);
        }
    }
}

#[cfg(feature = "defi")]
stream_binding! {
    DataActorPoolBinding {
        fn binding_subscribe_pool, subscribe_pool_native<T>(
            core,
            instrument_id: InstrumentId,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let topic = get_defi_pool_topic(instrument_id);
            let handler = TypedHandler::from(actor_callback!(core, "pool", T::handle_pool));

            core.subscribe_pool(topic, handler, instrument_id, client_id, params);
        }

        fn binding_unsubscribe_pool(
            core,
            instrument_id: InstrumentId,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_pool(instrument_id, client_id, params);
        }
    }
}

#[cfg(feature = "defi")]
stream_binding! {
    DataActorPoolSwapBinding {
        fn binding_subscribe_pool_swaps, subscribe_pool_swaps_native<T>(
            core,
            instrument_id: InstrumentId,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let topic = get_defi_pool_swaps_topic(instrument_id);
            let handler =
                TypedHandler::from(actor_callback!(core, "pool swap", T::handle_pool_swap));

            core.subscribe_pool_swaps(topic, handler, instrument_id, client_id, params);
        }

        fn binding_unsubscribe_pool_swaps(
            core,
            instrument_id: InstrumentId,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_pool_swaps(instrument_id, client_id, params);
        }
    }
}

#[cfg(feature = "defi")]
stream_binding! {
    DataActorPoolLiquidityUpdateBinding {
        fn binding_subscribe_pool_liquidity_updates, subscribe_pool_liquidity_updates_native<T>(
            core,
            instrument_id: InstrumentId,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let topic = get_defi_liquidity_topic(instrument_id);
            let handler =
                TypedHandler::from(actor_callback!(
                    core,
                    "pool liquidity update",
                    T::handle_pool_liquidity_update
                ));

            core.subscribe_pool_liquidity_updates(topic, handler, instrument_id, client_id, params);
        }

        fn binding_unsubscribe_pool_liquidity_updates(
            core,
            instrument_id: InstrumentId,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_pool_liquidity_updates(instrument_id, client_id, params);
        }
    }
}

#[cfg(feature = "defi")]
stream_binding! {
    DataActorPoolFeeCollectBinding {
        fn binding_subscribe_pool_fee_collects, subscribe_pool_fee_collects_native<T>(
            core,
            instrument_id: InstrumentId,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let topic = get_defi_collect_topic(instrument_id);
            let handler =
                TypedHandler::from(actor_callback!(
                    core,
                    "pool fee collect",
                    T::handle_pool_fee_collect
                ));

            core.subscribe_pool_fee_collects(topic, handler, instrument_id, client_id, params);
        }

        fn binding_unsubscribe_pool_fee_collects(
            core,
            instrument_id: InstrumentId,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_pool_fee_collects(instrument_id, client_id, params);
        }
    }
}

#[cfg(feature = "defi")]
stream_binding! {
    DataActorPoolFlashBinding {
        fn binding_subscribe_pool_flash_events, subscribe_pool_flash_events_native<T>(
            core,
            instrument_id: InstrumentId,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            let topic = get_defi_flash_topic(instrument_id);
            let handler =
                TypedHandler::from(actor_callback!(core, "pool flash", T::handle_pool_flash));

            core.subscribe_pool_flash_events(topic, handler, instrument_id, client_id, params);
        }

        fn binding_unsubscribe_pool_flash_events(
            core,
            instrument_id: InstrumentId,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) {
            core.unsubscribe_pool_flash_events(instrument_id, client_id, params);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    use indexmap::IndexMap;
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        data::BarType,
        identifiers::{InstrumentId, Symbol},
    };
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::{
        actor::{
            DataActorConfig,
            registry::{get_actor_unchecked, register_actor},
        },
        cache::Cache,
        clock::VirtualClock,
        component::Component,
        enums::ComponentState,
        messages::{
            data::{DataCommand, DataResponseEnvelope},
            system::{
                ComponentStateChanged, QueueCondition, QueueState, QueueStateChanged, SocketState,
                SocketStateChanged,
            },
        },
        msgbus::{
            self,
            stubs::{TypedIntoMessageSavingHandler, get_typed_into_message_saving_handler},
            switchboard::{MessagingSwitchboard, get_signal_topic},
        },
    };

    #[rstest]
    fn actor_behavior_requires_no_native_core() {
        assert_data_actor::<PortableActor<'_>>();
    }

    #[rstest]
    fn test_native_identity_and_clock_require_only_native_core() {
        assert_native_binding::<DataActorCore>();
    }

    macro_rules! forwarded_arg {
        ($arg:expr, $convert:path) => {
            $convert($arg).unwrap()
        };
        ($arg:expr) => {
            $arg
        };
    }

    macro_rules! test_stream_forwarding {
        ($test:ident, $(
            $binding:ident {
                $(
                    $facade:ident => $method:ident(
                        $($arg:ident: $arg_type:ty $([$convert:path])? = $expected:expr),+ $(,)?
                    ) $(-> $output:ty, $error:literal)?
                );+ $(;)?
            }
        ),+ $(,)?) => {
            #[rstest]
            fn $test() {
                struct Probe<'a>(&'a mut Vec<&'static str>);

                impl DataActor for Probe<'_> {}

                $(
                    impl $binding for Probe<'_> {
                        $(
                            fn $method(&mut self, $($arg: $arg_type),+) $(-> $output)? {
                                $(assert_eq!(
                                    forwarded_arg!($arg $(, $convert)?),
                                    forwarded_arg!($expected $(, $convert)?),
                                );)+
                                self.0.push(stringify!($method));
                                $(Err(anyhow::anyhow!($error)))?
                            }
                        )+
                    }
                )+

                let mut calls = Vec::new();
                let mut actor = Probe(&mut calls);
                $($(
                    test_stream_forwarding!(@result actor.$facade($($expected),+) $(, $error)?);
                )+)+
                assert_eq!(calls, [$($(stringify!($method)),+),+]);
            }
        };
        (@result $result:expr, $error:literal) => {
            assert_eq!($result.unwrap_err().to_string(), $error);
        };
        (@result $result:expr) => {
            let () = $result;
        };
    }

    macro_rules! test_instrument_stream {
        (
            $test:ident, $binding:ident,
            $subscribe:ident => $bind_subscribe:ident,
            $unsubscribe:ident => $bind_unsubscribe:ident $(,)?
        ) => {
            test_stream_forwarding! {
                $test,
                $binding {
                    $subscribe => $bind_subscribe(
                        ids: impl IntoInstrumentIds [IntoInstrumentIds::into_instrument_ids] =
                            instruments(),
                        client_id: Option<ClientId> = Some(subscription_client()),
                        params: Option<Params> = Some(subscription_params()),
                    );
                    $unsubscribe => $bind_unsubscribe(
                        ids: impl IntoInstrumentIds [IntoInstrumentIds::into_instrument_ids] =
                            removed_instrument(),
                        client_id: Option<ClientId> = Some(unsubscription_client()),
                        params: Option<Params> = Some(unsubscription_params()),
                    );
                }
            }
        };
    }

    fn instruments() -> [InstrumentId; 2] {
        [
            InstrumentId::from("ETH/USDT.SIM"),
            InstrumentId::from("BTC/USDT.SIM"),
        ]
    }

    fn bars() -> [BarType; 2] {
        [
            "ETH/USDT.SIM-1-MINUTE-LAST-INTERNAL".parse().unwrap(),
            "BTC/USDT.SIM-1-HOUR-LAST-EXTERNAL".parse().unwrap(),
        ]
    }

    fn removed_instrument() -> InstrumentId {
        instruments()[1]
    }

    fn option_series() -> OptionSeriesId {
        OptionSeriesId::new_derived(
            Venue::from("OPRA"),
            Ustr::from("AAPL"),
            Ustr::from("USD"),
            UnixNanos::from(1_711_036_800_000_000_000),
        )
    }

    fn option_range() -> StrikeRange {
        StrikeRange::AtmRelative {
            strikes_above: 7,
            strikes_below: 4,
        }
    }

    fn custom_type() -> DataType {
        DataType::new(
            "PortableData",
            Some(Params::new([("venue".to_string(), "SIM".into())].into())),
            Some("portable-3".to_string()),
        )
    }

    fn subscription_client() -> ClientId {
        ClientId::from("SUBSCRIBE-9")
    }

    fn unsubscription_client() -> ClientId {
        ClientId::from("UNSUBSCRIBE-7")
    }

    fn subscription_params() -> Params {
        Params::new([("route".to_string(), 59.into())].into())
    }

    fn unsubscription_params() -> Params {
        Params::new([("route".to_string(), 31.into())].into())
    }

    test_stream_forwarding! {
        test_core_free_actor_forwards_quotes,
        DataActorQuoteBinding {
            subscribe_quotes => binding_subscribe_quotes(
                instrument_ids: impl IntoInstrumentIds [IntoInstrumentIds::into_instrument_ids] =
                    instruments(),
                client_id: Option<ClientId> = Some(subscription_client()),
                params: Option<Params> = Some(subscription_params()),
            );
        },
        DataActorQuoteUnsubscribeBinding {
            unsubscribe_quotes => binding_unsubscribe_quotes(
                instrument_ids: impl IntoInstrumentIds [IntoInstrumentIds::into_instrument_ids] =
                    removed_instrument(),
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    test_instrument_stream!(
        test_core_free_actor_forwards_trades,
        DataActorTradeBinding,
        subscribe_trades => binding_subscribe_trades,
        unsubscribe_trades => binding_unsubscribe_trades,
    );

    test_stream_forwarding! {
        test_core_free_actor_forwards_bars,
        DataActorBarBinding {
            subscribe_bars => binding_subscribe_bars(
                bar_types: impl IntoBarTypes [IntoBarTypes::into_bar_types] = bars(),
                client_id: Option<ClientId> = Some(subscription_client()),
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_bars => binding_unsubscribe_bars(
                bar_types: impl IntoBarTypes [IntoBarTypes::into_bar_types] = bars()[1],
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    test_stream_forwarding! {
        test_core_free_actor_forwards_book_deltas,
        DataActorBookDeltaBinding {
            subscribe_book_deltas => binding_subscribe_book_deltas(
                instrument_ids: impl IntoInstrumentIds [IntoInstrumentIds::into_instrument_ids] =
                    instruments(),
                book_type: BookType = BookType::L3_MBO,
                depth: Option<NonZeroUsize> = NonZeroUsize::new(7),
                client_id: Option<ClientId> = Some(subscription_client()),
                managed: bool = true,
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_book_deltas => binding_unsubscribe_book_deltas(
                instrument_ids: impl IntoInstrumentIds [IntoInstrumentIds::into_instrument_ids] =
                    removed_instrument(),
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    test_stream_forwarding! {
        test_core_free_actor_forwards_book_depth,
        DataActorBookDepthBinding {
            subscribe_book_depth => binding_subscribe_book_depth(
                instrument_ids: impl IntoInstrumentIds [IntoInstrumentIds::into_instrument_ids] =
                    instruments(),
                book_type: BookType = BookType::L3_MBO,
                depth: Option<NonZeroUsize> = NonZeroUsize::new(7),
                client_id: Option<ClientId> = Some(subscription_client()),
                managed: bool = true,
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_book_depth => binding_unsubscribe_book_depth(
                instrument_ids: impl IntoInstrumentIds [IntoInstrumentIds::into_instrument_ids] =
                    removed_instrument(),
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    test_stream_forwarding! {
        test_core_free_actor_forwards_book_at_interval,
        DataActorBookIntervalBinding {
            subscribe_book_at_interval => binding_subscribe_book_at_interval(
                instrument_ids: impl IntoInstrumentIds [IntoInstrumentIds::into_instrument_ids] =
                    instruments(),
                book_type: BookType = BookType::L3_MBO,
                depth: Option<NonZeroUsize> = NonZeroUsize::new(7),
                interval_ms: NonZeroUsize = NonZeroUsize::new(347).unwrap(),
                client_id: Option<ClientId> = Some(subscription_client()),
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_book_at_interval => binding_unsubscribe_book_at_interval(
                instrument_ids: impl IntoInstrumentIds [IntoInstrumentIds::into_instrument_ids] =
                    removed_instrument(),
                interval_ms: NonZeroUsize = NonZeroUsize::new(347).unwrap(),
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    test_stream_forwarding! {
        test_core_free_actor_forwards_instruments,
        DataActorInstrumentsBinding {
            subscribe_instruments => binding_subscribe_instruments(
                venue: Venue = Venue::from("XNAS"),
                client_id: Option<ClientId> = Some(subscription_client()),
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_instruments => binding_unsubscribe_instruments(
                venue: Venue = Venue::from("XNAS"),
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    test_instrument_stream!(
        test_core_free_actor_forwards_instrument,
        DataActorInstrumentBinding,
        subscribe_instrument => binding_subscribe_instrument,
        unsubscribe_instrument => binding_unsubscribe_instrument,
    );

    test_instrument_stream!(
        test_core_free_actor_forwards_mark_prices,
        DataActorMarkPriceBinding,
        subscribe_mark_prices => binding_subscribe_mark_prices,
        unsubscribe_mark_prices => binding_unsubscribe_mark_prices,
    );

    test_instrument_stream!(
        test_core_free_actor_forwards_index_prices,
        DataActorIndexPriceBinding,
        subscribe_index_prices => binding_subscribe_index_prices,
        unsubscribe_index_prices => binding_unsubscribe_index_prices,
    );

    test_instrument_stream!(
        test_core_free_actor_forwards_funding_rates,
        DataActorFundingRateBinding,
        subscribe_funding_rates => binding_subscribe_funding_rates,
        unsubscribe_funding_rates => binding_unsubscribe_funding_rates,
    );

    test_instrument_stream!(
        test_core_free_actor_forwards_instrument_status,
        DataActorInstrumentStatusBinding,
        subscribe_instrument_status => binding_subscribe_instrument_status,
        unsubscribe_instrument_status => binding_unsubscribe_instrument_status,
    );

    test_instrument_stream!(
        test_core_free_actor_forwards_instrument_close,
        DataActorInstrumentCloseBinding,
        subscribe_instrument_close => binding_subscribe_instrument_close,
        unsubscribe_instrument_close => binding_unsubscribe_instrument_close,
    );

    test_instrument_stream!(
        test_core_free_actor_forwards_option_greeks,
        DataActorOptionGreeksBinding,
        subscribe_option_greeks => binding_subscribe_option_greeks,
        unsubscribe_option_greeks => binding_unsubscribe_option_greeks,
    );

    test_stream_forwarding! {
        test_core_free_actor_forwards_option_chain,
        DataActorOptionChainBinding {
            subscribe_option_chain => binding_subscribe_option_chain(
                series_id: OptionSeriesId = option_series(),
                strike_range: StrikeRange = option_range(),
                snapshot_interval_ms: Option<u64> = Some(3_117),
                client_id: Option<ClientId> = Some(subscription_client()),
                leg_source: OptionChainLegSource = OptionChainLegSource::Trades,
                atm_reference: Option<OptionChainReference> = Some(OptionChainReference::Bar {
                    bar_type: bars()[1],
                }),
                params: Option<Params> = Some(subscription_params()),
            ) -> anyhow::Result<()>, "option chain binding rejected the subscription";
            unsubscribe_option_chain => binding_unsubscribe_option_chain(
                series_id: OptionSeriesId = option_series(),
                client_id: Option<ClientId> = Some(unsubscription_client()),
            );
        }
    }

    test_stream_forwarding! {
        test_core_free_actor_forwards_data,
        DataActorCustomDataBinding {
            subscribe_data => binding_subscribe_data(
                data_type: DataType = custom_type(),
                client_id: Option<ClientId> = Some(subscription_client()),
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_data => binding_unsubscribe_data(
                data_type: DataType = custom_type(),
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    #[cfg(feature = "defi")]
    test_stream_forwarding! {
        test_core_free_actor_forwards_blocks,
        DataActorBlockBinding {
            subscribe_blocks => binding_subscribe_blocks(
                chain: Blockchain = Blockchain::Ethereum,
                client_id: Option<ClientId> = Some(subscription_client()),
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_blocks => binding_unsubscribe_blocks(
                chain: Blockchain = Blockchain::Ethereum,
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    #[cfg(feature = "defi")]
    test_stream_forwarding! {
        test_core_free_actor_forwards_pool,
        DataActorPoolBinding {
            subscribe_pool => binding_subscribe_pool(
                instrument_id: InstrumentId = instruments()[0],
                client_id: Option<ClientId> = Some(subscription_client()),
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_pool => binding_unsubscribe_pool(
                instrument_id: InstrumentId = instruments()[1],
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    #[cfg(feature = "defi")]
    test_stream_forwarding! {
        test_core_free_actor_forwards_pool_swaps,
        DataActorPoolSwapBinding {
            subscribe_pool_swaps => binding_subscribe_pool_swaps(
                instrument_id: InstrumentId = instruments()[0],
                client_id: Option<ClientId> = Some(subscription_client()),
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_pool_swaps => binding_unsubscribe_pool_swaps(
                instrument_id: InstrumentId = instruments()[1],
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    #[cfg(feature = "defi")]
    test_stream_forwarding! {
        test_core_free_actor_forwards_pool_liquidity_updates,
        DataActorPoolLiquidityUpdateBinding {
            subscribe_pool_liquidity_updates => binding_subscribe_pool_liquidity_updates(
                instrument_id: InstrumentId = instruments()[0],
                client_id: Option<ClientId> = Some(subscription_client()),
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_pool_liquidity_updates => binding_unsubscribe_pool_liquidity_updates(
                instrument_id: InstrumentId = instruments()[1],
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    #[cfg(feature = "defi")]
    test_stream_forwarding! {
        test_core_free_actor_forwards_pool_fee_collects,
        DataActorPoolFeeCollectBinding {
            subscribe_pool_fee_collects => binding_subscribe_pool_fee_collects(
                instrument_id: InstrumentId = instruments()[0],
                client_id: Option<ClientId> = Some(subscription_client()),
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_pool_fee_collects => binding_unsubscribe_pool_fee_collects(
                instrument_id: InstrumentId = instruments()[1],
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    #[cfg(feature = "defi")]
    test_stream_forwarding! {
        test_core_free_actor_forwards_pool_flash_events,
        DataActorPoolFlashBinding {
            subscribe_pool_flash_events => binding_subscribe_pool_flash_events(
                instrument_id: InstrumentId = instruments()[0],
                client_id: Option<ClientId> = Some(subscription_client()),
                params: Option<Params> = Some(subscription_params()),
            );
            unsubscribe_pool_flash_events => binding_unsubscribe_pool_flash_events(
                instrument_id: InstrumentId = instruments()[1],
                client_id: Option<ClientId> = Some(unsubscription_client()),
                params: Option<Params> = Some(unsubscription_params()),
            );
        }
    }

    fn assert_data_actor<T: DataActor>() {
        let _: fn(&mut T) -> anyhow::Result<()> = T::on_start;
    }

    fn assert_native_binding<T: DataActorNative>() {
        let _: fn(&T) -> ActorId = T::binding_actor_id;
        let _: fn(&T) -> ClockApi<'_> = T::binding_clock;
    }

    struct PortableActor<'a> {
        _marker: &'a (),
    }

    impl DataActor for PortableActor<'_> {}

    impl DataActorQuoteBinding for PortableActor<'_> {
        fn binding_subscribe_quotes(
            &mut self,
            _instrument_ids: impl IntoInstrumentIds,
            _client_id: Option<ClientId>,
            _params: Option<Params>,
        ) {
        }
    }

    #[rstest]
    fn test_core_free_actor_can_implement_only_quote_subscribe() {
        let marker = ();
        let mut actor = PortableActor { _marker: &marker };
        actor.subscribe_quotes(
            instruments(),
            Some(subscription_client()),
            Some(subscription_params()),
        );
    }

    #[rstest]
    fn test_native_unsized_non_debug_non_static_bindings() {
        struct NonDebugNonStaticActor<'a> {
            core: DataActorCore,
            _borrow: &'a (),
        }

        impl DataActor for NonDebugNonStaticActor<'_> {}

        impl DataActorNative for NonDebugNonStaticActor<'_> {
            fn core(&self) -> &DataActorCore {
                &self.core
            }

            fn core_mut(&mut self) -> &mut DataActorCore {
                &mut self.core
            }
        }

        fn assert_unsized_bindings<T: DataActor + DataActorNative + ?Sized>() {
            let _: fn(&T) -> Option<TraderId> = T::trader_id;
            let _: fn(&T) -> bool = T::is_registered;
            let _: fn(&T) -> &DataActorConfig = T::config;
            let _: fn(&T) -> CacheApi<'_> = T::cache;
            let _: fn(&T, Option<String>) = T::shutdown_system;
            let _: fn(&T, &DataType, &CustomData) = T::publish_data;
            let _: fn(&T, &str, String, UnixNanos) = T::publish_signal;
            let _: fn(&T, SyntheticInstrument) -> anyhow::Result<()> = T::add_synthetic;
            let _: fn(&T, SyntheticInstrument) -> anyhow::Result<()> = T::update_synthetic;
            let _: fn(&mut T, Vec<UUID4>, Option<UUID4>) -> anyhow::Result<UUID4> =
                T::request_group;
            #[cfg(feature = "live")]
            let _: fn(&T, ClientId, &str) -> anyhow::Result<()> = T::reconnect_socket;
        }

        assert_unsized_bindings::<NonDebugNonStaticActor<'_>>();
        let marker = ();

        let mut actor = NonDebugNonStaticActor {
            core: DataActorCore::new(DataActorConfig::default()),
            _borrow: &marker,
        };

        assert_eq!(actor.trader_id(), None);
        assert!(!actor.is_registered());
        assert_eq!(actor.config().actor_id, None);
        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        actor
            .core
            .register(TraderId::from("TRADER-UNSIZED"), clock, cache)
            .unwrap();
        assert_eq!(actor.trader_id(), Some(TraderId::from("TRADER-UNSIZED")));
        assert!(actor.is_registered());
        let _cache = actor.cache();
        assert!(actor.request_group(vec![], None).is_err());
    }

    #[rstest]
    fn test_core_free_actor_forwards_identity_config_cache_control_publish_and_synthetics() {
        struct NativeDelegate(DataActorCore);

        impl DataActor for NativeDelegate {}

        impl DataActorNative for NativeDelegate {
            fn core(&self) -> &DataActorCore {
                &self.0
            }

            fn core_mut(&mut self) -> &mut DataActorCore {
                &mut self.0
            }
        }

        struct ControlProbe<'a> {
            config: DataActorConfig,
            native: &'a NativeDelegate,
            calls: RefCell<Vec<String>>,
        }

        impl DataActor for ControlProbe<'_> {}

        impl DataActorIdentityBinding for ControlProbe<'_> {
            fn binding_trader_id(&self) -> Option<TraderId> {
                self.calls.borrow_mut().push("trader_id".to_string());
                Some(TraderId::from("TRADER-PORTABLE"))
            }

            fn binding_is_registered(&self) -> bool {
                self.calls.borrow_mut().push("is_registered".to_string());
                true
            }
        }

        impl DataActorConfigBinding for ControlProbe<'_> {
            fn binding_config(&self) -> &DataActorConfig {
                self.calls.borrow_mut().push("config".to_string());
                &self.config
            }
        }

        impl DataActorCacheBinding for ControlProbe<'_> {
            fn binding_cache(&self) -> CacheApi<'_> {
                self.calls.borrow_mut().push("cache".to_string());
                DataActor::cache(self.native)
            }
        }

        impl DataActorSystemBinding for ControlProbe<'_> {
            fn binding_shutdown_system(&self, reason: Option<String>) {
                self.calls
                    .borrow_mut()
                    .push(format!("shutdown_system:{reason:?}"));
            }
        }

        impl DataActorPublishBinding for ControlProbe<'_> {
            fn binding_publish_data(&self, data_type: &DataType, data: &CustomData) {
                self.calls.borrow_mut().push(format!(
                    "publish_data:{}:{}",
                    data_type.type_name(),
                    data.data_type.type_name()
                ));
            }

            fn binding_publish_signal(&self, name: &str, value: String, ts_event: UnixNanos) {
                self.calls.borrow_mut().push(format!(
                    "publish_signal:{name}:{value}:{}",
                    ts_event.as_u64()
                ));
            }
        }

        impl DataActorSyntheticBinding for ControlProbe<'_> {
            fn binding_add_synthetic(&self, synthetic: SyntheticInstrument) -> anyhow::Result<()> {
                self.calls
                    .borrow_mut()
                    .push(format!("add_synthetic:{}", synthetic.id));
                Ok(())
            }

            fn binding_update_synthetic(
                &self,
                synthetic: SyntheticInstrument,
            ) -> anyhow::Result<()> {
                self.calls
                    .borrow_mut()
                    .push(format!("update_synthetic:{}", synthetic.id));
                anyhow::bail!("synthetic update rejected")
            }
        }

        #[cfg(feature = "live")]
        impl DataActorSocketReconnectBinding for ControlProbe<'_> {
            fn binding_reconnect_socket(
                &self,
                client_id: ClientId,
                endpoint: &str,
            ) -> anyhow::Result<()> {
                self.calls
                    .borrow_mut()
                    .push(format!("reconnect_socket:{client_id}:{endpoint}"));
                anyhow::bail!("reconnect rejected")
            }
        }

        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut native = NativeDelegate(DataActorCore::new(DataActorConfig::default()));
        native
            .0
            .register(TraderId::from("TRADER-NATIVE"), clock, cache)
            .unwrap();
        let actor_id = ActorId::from("PORTABLE-CTRL-001");

        let probe = ControlProbe {
            config: DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            },
            native: &native,
            calls: RefCell::new(Vec::new()),
        };

        assert_eq!(probe.trader_id(), Some(TraderId::from("TRADER-PORTABLE")));
        assert!(probe.is_registered());
        assert_eq!(probe.config().actor_id, Some(actor_id));
        assert!(
            probe
                .cache()
                .instruments(&Venue::from("SIM"), None)
                .is_empty()
        );
        probe.shutdown_system(Some("maintenance".to_string()));

        let payload_signal = Signal::new(
            Ustr::from("alpha"),
            "1.5".to_string(),
            UnixNanos::from(42),
            UnixNanos::from(42),
        );

        let routing_type = DataType::new("RoutedData", None, None);
        let custom = CustomData::new(Arc::new(payload_signal), custom_type());
        probe.publish_data(&routing_type, &custom);
        probe.publish_signal("beta", "2.5".to_string(), UnixNanos::from(99));

        let synthetic = SyntheticInstrument::build_checked(
            Symbol::from("ETH-BTC"),
            2,
            vec![instruments()[0], instruments()[1]],
            "ETH/USDT.SIM / BTC/USDT.SIM",
            UnixNanos::from(1),
            UnixNanos::from(1),
        )
        .unwrap();
        probe.add_synthetic(synthetic.clone()).unwrap();
        assert_eq!(
            probe.update_synthetic(synthetic).unwrap_err().to_string(),
            "synthetic update rejected"
        );

        #[cfg(feature = "live")]
        assert_eq!(
            probe
                .reconnect_socket(ClientId::from("BINANCE"), "market")
                .unwrap_err()
                .to_string(),
            "reconnect rejected"
        );

        let expected = vec![
            "trader_id".to_string(),
            "is_registered".to_string(),
            "config".to_string(),
            "cache".to_string(),
            "shutdown_system:Some(\"maintenance\")".to_string(),
            "publish_data:RoutedData:PortableData".to_string(),
            "publish_signal:beta:2.5:99".to_string(),
            "add_synthetic:ETH-BTC.SYNTH".to_string(),
            "update_synthetic:ETH-BTC.SYNTH".to_string(),
            #[cfg(feature = "live")]
            "reconnect_socket:BINANCE:market".to_string(),
        ];
        assert_eq!(*probe.calls.borrow(), expected);
    }

    #[rstest]
    fn test_core_free_actor_forwards_signal_and_system_subscriptions() {
        struct SystemSubProbe {
            calls: Vec<String>,
        }

        impl DataActor for SystemSubProbe {}

        impl DataActorSignalBinding for SystemSubProbe {
            fn binding_subscribe_signal(&mut self, name: &str, priority: Option<u32>) {
                self.calls
                    .push(format!("subscribe_signal:{name}:{priority:?}"));
            }

            fn binding_unsubscribe_signal(&mut self, name: &str) {
                self.calls.push(format!("unsubscribe_signal:{name}"));
            }
        }

        impl DataActorComponentStateBinding for SystemSubProbe {
            fn binding_subscribe_component_state(
                &mut self,
                component_id: Option<ComponentId>,
                priority: Option<u32>,
            ) {
                self.calls.push(format!(
                    "subscribe_component_state:{component_id:?}:{priority:?}"
                ));
            }

            fn binding_unsubscribe_component_state(&mut self, component_id: Option<ComponentId>) {
                self.calls
                    .push(format!("unsubscribe_component_state:{component_id:?}"));
            }
        }

        impl DataActorQueueStateBinding for SystemSubProbe {
            fn binding_subscribe_queue_state(
                &mut self,
                channel: Option<SystemChannel>,
                priority: Option<u32>,
            ) {
                self.calls
                    .push(format!("subscribe_queue_state:{channel:?}:{priority:?}"));
            }

            fn binding_unsubscribe_queue_state(&mut self, channel: Option<SystemChannel>) {
                self.calls
                    .push(format!("unsubscribe_queue_state:{channel:?}"));
            }
        }

        impl DataActorSocketStateBinding for SystemSubProbe {
            fn binding_subscribe_socket_state(
                &mut self,
                client_id: Option<ClientId>,
                endpoint: Option<&str>,
                priority: Option<u32>,
            ) {
                self.calls.push(format!(
                    "subscribe_socket_state:{client_id:?}:{endpoint:?}:{priority:?}"
                ));
            }

            fn binding_unsubscribe_socket_state(
                &mut self,
                client_id: Option<ClientId>,
                endpoint: Option<&str>,
            ) {
                self.calls.push(format!(
                    "unsubscribe_socket_state:{client_id:?}:{endpoint:?}"
                ));
            }
        }

        let mut probe = SystemSubProbe { calls: Vec::new() };
        let comp_id = ComponentId::from("STRAT-001");
        let client_id = ClientId::from("BINANCE");

        probe.subscribe_signal("alpha", Some(5));
        probe.unsubscribe_signal("alpha");
        probe.subscribe_component_state(Some(comp_id), Some(10));
        probe.unsubscribe_component_state(Some(comp_id));
        probe.subscribe_queue_state(Some(SystemChannel::DataEvents), Some(3));
        probe.unsubscribe_queue_state(Some(SystemChannel::DataEvents));
        probe.subscribe_socket_state(Some(client_id), Some("public"), Some(7));
        probe.unsubscribe_socket_state(Some(client_id), Some("public"));

        assert_eq!(
            probe.calls,
            vec![
                "subscribe_signal:alpha:Some(5)",
                "unsubscribe_signal:alpha",
                "subscribe_component_state:Some(\"STRAT-001\"):Some(10)",
                "unsubscribe_component_state:Some(\"STRAT-001\")",
                "subscribe_queue_state:Some(DataEvents):Some(3)",
                "unsubscribe_queue_state:Some(DataEvents)",
                "subscribe_socket_state:Some(\"BINANCE\"):Some(\"public\"):Some(7)",
                "unsubscribe_socket_state:Some(\"BINANCE\"):Some(\"public\")",
            ]
        );
    }

    #[rstest]
    fn test_core_free_actor_forwards_requests_and_request_groups() {
        struct RequestProbe {
            calls: Vec<&'static str>,
            expected_start: Option<Timestamp>,
            expected_end: Option<Timestamp>,
            expected_limit: Option<NonZeroUsize>,
            expected_depth: Option<NonZeroUsize>,
            expected_client: ClientId,
            expected_params: Params,
            expected_ids: Vec<UUID4>,
            expected_group_id: UUID4,
            returned_ids: Vec<UUID4>,
            fail_next: bool,
        }

        impl RequestProbe {
            fn record(&mut self, name: &'static str) -> anyhow::Result<UUID4> {
                self.calls.push(name);

                if self.fail_next {
                    self.fail_next = false;
                    anyhow::bail!("{name} rejected");
                }

                let id = UUID4::new();
                self.returned_ids.push(id);
                Ok(id)
            }
        }

        impl DataActor for RequestProbe {}

        impl DataActorRequestBinding for RequestProbe {
            fn binding_request_data(
                &mut self,
                data_type: DataType,
                client_id: ClientId,
                start: Option<Timestamp>,
                end: Option<Timestamp>,
                limit: Option<NonZeroUsize>,
                params: Option<Params>,
            ) -> anyhow::Result<UUID4> {
                anyhow::ensure!(data_type == custom_type());
                anyhow::ensure!(client_id == self.expected_client);
                anyhow::ensure!(start == self.expected_start);
                anyhow::ensure!(end == self.expected_end);
                anyhow::ensure!(limit == self.expected_limit);
                anyhow::ensure!(params == Some(self.expected_params.clone()));
                self.record("request_data")
            }

            fn binding_request_instrument(
                &mut self,
                instrument_ids: impl IntoInstrumentIds,
                start: Option<Timestamp>,
                end: Option<Timestamp>,
                client_id: Option<ClientId>,
                params: Option<Params>,
            ) -> anyhow::Result<UUID4> {
                anyhow::ensure!(instrument_ids.into_instrument_ids()? == instruments().to_vec());
                anyhow::ensure!(start == self.expected_start);
                anyhow::ensure!(end == self.expected_end);
                anyhow::ensure!(client_id == Some(self.expected_client));
                anyhow::ensure!(params == Some(self.expected_params.clone()));
                self.record("request_instrument")
            }

            fn binding_request_instruments(
                &mut self,
                venue: Option<Venue>,
                start: Option<Timestamp>,
                end: Option<Timestamp>,
                client_id: Option<ClientId>,
                params: Option<Params>,
            ) -> anyhow::Result<UUID4> {
                anyhow::ensure!(venue == Some(Venue::from("XNAS")));
                anyhow::ensure!(start == self.expected_start);
                anyhow::ensure!(end == self.expected_end);
                anyhow::ensure!(client_id == Some(self.expected_client));
                anyhow::ensure!(params == Some(self.expected_params.clone()));
                self.record("request_instruments")
            }

            fn binding_request_book_snapshot(
                &mut self,
                instrument_ids: impl IntoInstrumentIds,
                depth: Option<NonZeroUsize>,
                client_id: Option<ClientId>,
                params: Option<Params>,
            ) -> anyhow::Result<UUID4> {
                anyhow::ensure!(instrument_ids.into_instrument_ids()? == instruments().to_vec());
                anyhow::ensure!(depth == self.expected_depth);
                anyhow::ensure!(client_id == Some(self.expected_client));
                anyhow::ensure!(params == Some(self.expected_params.clone()));
                self.record("request_book_snapshot")
            }

            fn binding_request_book_deltas(
                &mut self,
                instrument_ids: impl IntoInstrumentIds,
                start: Option<Timestamp>,
                end: Option<Timestamp>,
                limit: Option<NonZeroUsize>,
                client_id: Option<ClientId>,
                params: Option<Params>,
            ) -> anyhow::Result<UUID4> {
                anyhow::ensure!(instrument_ids.into_instrument_ids()? == instruments().to_vec());
                anyhow::ensure!(start == self.expected_start);
                anyhow::ensure!(end == self.expected_end);
                anyhow::ensure!(limit == self.expected_limit);
                anyhow::ensure!(client_id == Some(self.expected_client));
                anyhow::ensure!(params == Some(self.expected_params.clone()));
                self.record("request_book_deltas")
            }

            fn binding_request_book_depth(
                &mut self,
                instrument_ids: impl IntoInstrumentIds,
                start: Option<Timestamp>,
                end: Option<Timestamp>,
                limit: Option<NonZeroUsize>,
                depth: Option<NonZeroUsize>,
                client_id: Option<ClientId>,
                params: Option<Params>,
            ) -> anyhow::Result<UUID4> {
                anyhow::ensure!(instrument_ids.into_instrument_ids()? == instruments().to_vec());
                anyhow::ensure!(start == self.expected_start);
                anyhow::ensure!(end == self.expected_end);
                anyhow::ensure!(limit == self.expected_limit);
                anyhow::ensure!(depth == self.expected_depth);
                anyhow::ensure!(client_id == Some(self.expected_client));
                anyhow::ensure!(params == Some(self.expected_params.clone()));
                self.record("request_book_depth")
            }

            fn binding_request_quotes(
                &mut self,
                instrument_ids: impl IntoInstrumentIds,
                start: Option<Timestamp>,
                end: Option<Timestamp>,
                limit: Option<NonZeroUsize>,
                client_id: Option<ClientId>,
                params: Option<Params>,
            ) -> anyhow::Result<UUID4> {
                anyhow::ensure!(instrument_ids.into_instrument_ids()? == instruments().to_vec());
                anyhow::ensure!(start == self.expected_start);
                anyhow::ensure!(end == self.expected_end);
                anyhow::ensure!(limit == self.expected_limit);
                anyhow::ensure!(client_id == Some(self.expected_client));
                anyhow::ensure!(params == Some(self.expected_params.clone()));
                self.record("request_quotes")
            }

            fn binding_request_trades(
                &mut self,
                instrument_ids: impl IntoInstrumentIds,
                start: Option<Timestamp>,
                end: Option<Timestamp>,
                limit: Option<NonZeroUsize>,
                client_id: Option<ClientId>,
                params: Option<Params>,
            ) -> anyhow::Result<UUID4> {
                anyhow::ensure!(instrument_ids.into_instrument_ids()? == instruments().to_vec());
                anyhow::ensure!(start == self.expected_start);
                anyhow::ensure!(end == self.expected_end);
                anyhow::ensure!(limit == self.expected_limit);
                anyhow::ensure!(client_id == Some(self.expected_client));
                anyhow::ensure!(params == Some(self.expected_params.clone()));
                self.record("request_trades")
            }

            fn binding_request_bars(
                &mut self,
                bar_types: impl IntoBarTypes,
                start: Option<Timestamp>,
                end: Option<Timestamp>,
                limit: Option<NonZeroUsize>,
                client_id: Option<ClientId>,
                params: Option<Params>,
            ) -> anyhow::Result<UUID4> {
                anyhow::ensure!(bar_types.into_bar_types()? == bars().to_vec());
                anyhow::ensure!(start == self.expected_start);
                anyhow::ensure!(end == self.expected_end);
                anyhow::ensure!(limit == self.expected_limit);
                anyhow::ensure!(client_id == Some(self.expected_client));
                anyhow::ensure!(params == Some(self.expected_params.clone()));
                self.record("request_bars")
            }

            fn binding_request_funding_rates(
                &mut self,
                instrument_ids: impl IntoInstrumentIds,
                start: Option<Timestamp>,
                end: Option<Timestamp>,
                limit: Option<NonZeroUsize>,
                client_id: Option<ClientId>,
                params: Option<Params>,
            ) -> anyhow::Result<UUID4> {
                anyhow::ensure!(instrument_ids.into_instrument_ids()? == instruments().to_vec());
                anyhow::ensure!(start == self.expected_start);
                anyhow::ensure!(end == self.expected_end);
                anyhow::ensure!(limit == self.expected_limit);
                anyhow::ensure!(client_id == Some(self.expected_client));
                anyhow::ensure!(params == Some(self.expected_params.clone()));
                self.record("request_funding_rates")
            }
        }

        impl DataActorRequestGroupBinding for RequestProbe {
            fn binding_request_group(
                &mut self,
                request_ids: Vec<UUID4>,
                request_id: Option<UUID4>,
            ) -> anyhow::Result<UUID4> {
                anyhow::ensure!(request_ids == self.expected_ids);
                anyhow::ensure!(request_id == Some(self.expected_group_id));
                self.record("request_group")
            }
        }

        let start = Some(Timestamp::from_second(1_700_000_000).unwrap());
        let end = Some(Timestamp::from_second(1_700_003_600).unwrap());
        let limit = NonZeroUsize::new(250);
        let depth = NonZeroUsize::new(25);
        let client_id = subscription_client();
        let params = subscription_params();
        let child_ids = vec![UUID4::new(), UUID4::new()];
        let expected_group_id = UUID4::new();

        let mut probe = RequestProbe {
            calls: Vec::new(),
            expected_start: start,
            expected_end: end,
            expected_limit: limit,
            expected_depth: depth,
            expected_client: client_id,
            expected_params: params.clone(),
            expected_ids: child_ids.clone(),
            expected_group_id,
            returned_ids: Vec::new(),
            fail_next: false,
        };

        let actual_ids = vec![
            probe
                .request_data(
                    custom_type(),
                    client_id,
                    start,
                    end,
                    limit,
                    Some(params.clone()),
                )
                .unwrap(),
            probe
                .request_instrument(
                    instruments(),
                    start,
                    end,
                    Some(client_id),
                    Some(params.clone()),
                )
                .unwrap(),
            probe
                .request_instruments(
                    Some(Venue::from("XNAS")),
                    start,
                    end,
                    Some(client_id),
                    Some(params.clone()),
                )
                .unwrap(),
            probe
                .request_book_snapshot(instruments(), depth, Some(client_id), Some(params.clone()))
                .unwrap(),
            probe
                .request_book_deltas(
                    instruments(),
                    start,
                    end,
                    limit,
                    Some(client_id),
                    Some(params.clone()),
                )
                .unwrap(),
            probe
                .request_book_depth(
                    instruments(),
                    start,
                    end,
                    limit,
                    depth,
                    Some(client_id),
                    Some(params.clone()),
                )
                .unwrap(),
            probe
                .request_quotes(
                    instruments(),
                    start,
                    end,
                    limit,
                    Some(client_id),
                    Some(params.clone()),
                )
                .unwrap(),
            probe
                .request_trades(
                    instruments(),
                    start,
                    end,
                    limit,
                    Some(client_id),
                    Some(params.clone()),
                )
                .unwrap(),
            probe
                .request_bars(
                    bars(),
                    start,
                    end,
                    limit,
                    Some(client_id),
                    Some(params.clone()),
                )
                .unwrap(),
            probe
                .request_funding_rates(
                    instruments(),
                    start,
                    end,
                    limit,
                    Some(client_id),
                    Some(params.clone()),
                )
                .unwrap(),
            probe
                .request_group(child_ids.clone(), Some(expected_group_id))
                .unwrap(),
        ];

        assert_eq!(actual_ids, probe.returned_ids);

        probe.fail_next = true;
        assert_eq!(
            probe
                .request_quotes(
                    instruments(),
                    start,
                    end,
                    limit,
                    Some(client_id),
                    Some(params),
                )
                .unwrap_err()
                .to_string(),
            "request_quotes rejected"
        );

        probe.fail_next = true;
        assert_eq!(
            probe
                .request_group(child_ids, Some(expected_group_id))
                .unwrap_err()
                .to_string(),
            "request_group rejected"
        );

        assert_eq!(
            probe.calls,
            vec![
                "request_data",
                "request_instrument",
                "request_instruments",
                "request_book_snapshot",
                "request_book_deltas",
                "request_book_depth",
                "request_quotes",
                "request_trades",
                "request_bars",
                "request_funding_rates",
                "request_group",
                "request_quotes",
                "request_group",
            ]
        );
    }

    #[rstest]
    fn test_native_signal_and_system_subscriptions_deliver_events() {
        #[derive(Debug)]
        struct RecordingSystemActor {
            core: DataActorCore,
            signals: Rc<RefCell<Vec<String>>>,
            component_states: Rc<RefCell<Vec<ComponentState>>>,
            queue_states: Rc<RefCell<Vec<SystemChannel>>>,
            socket_states: Rc<RefCell<Vec<SocketState>>>,
        }

        impl DataActorNative for RecordingSystemActor {
            fn core(&self) -> &DataActorCore {
                &self.core
            }

            fn core_mut(&mut self) -> &mut DataActorCore {
                &mut self.core
            }
        }

        impl DataActor for RecordingSystemActor {
            fn on_signal(&mut self, signal: &Signal) -> anyhow::Result<()> {
                self.signals.borrow_mut().push(signal.value.clone());
                Ok(())
            }

            fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
                self.component_states.borrow_mut().push(event.state);
                Ok(())
            }

            fn on_queue_state(&mut self, event: &QueueStateChanged) -> anyhow::Result<()> {
                self.queue_states.borrow_mut().push(event.channel);
                Ok(())
            }

            fn on_socket_state(&mut self, event: &SocketStateChanged) -> anyhow::Result<()> {
                self.socket_states.borrow_mut().push(event.state);
                Ok(())
            }
        }

        let unique = UUID4::new();
        let actor_id = ActorId::from(format!("SYS-NATIVE-{unique}"));
        let trader_id = TraderId::from("TRADER-SYS");
        let signals = Rc::new(RefCell::new(Vec::new()));
        let component_states = Rc::new(RefCell::new(Vec::new()));
        let queue_states = Rc::new(RefCell::new(Vec::new()));
        let socket_states = Rc::new(RefCell::new(Vec::new()));

        let mut actor = RecordingSystemActor {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }),
            signals: signals.clone(),
            component_states: component_states.clone(),
            queue_states: queue_states.clone(),
            socket_states: socket_states.clone(),
        };

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        actor.core.register(trader_id, clock, cache).unwrap();
        Component::initialize(&mut actor).unwrap();
        Component::start(&mut actor).unwrap();

        let signal_name = format!("sig_{unique}");
        let watched_component = ComponentId::from(format!("COMP-{unique}"));
        let watched_client = ClientId::from(format!("CLIENT-{unique}"));

        register_actor(actor);

        {
            let mut registered = get_actor_unchecked::<RecordingSystemActor>(&actor_id.inner());
            subscribe_signal_native::<RecordingSystemActor>(
                registered.core_mut(),
                &signal_name,
                None,
            );
            subscribe_component_state_native(&mut *registered, Some(watched_component), None);
            subscribe_queue_state_native::<RecordingSystemActor>(
                registered.core_mut(),
                Some(SystemChannel::DataEvents),
                None,
            );
            subscribe_socket_state_native::<RecordingSystemActor>(
                registered.core_mut(),
                Some(watched_client),
                Some("ws"),
                None,
            );
        }

        let signal = Signal::new(
            Ustr::from(&signal_name),
            "42".to_string(),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );

        let signal_data = CustomData::new(
            Arc::new(signal),
            DataType::new(&format!("Signal{}", signal_name.to_uppercase()), None, None),
        );

        let signal_topic = get_signal_topic(&signal_name);
        msgbus::publish_any(signal_topic, &signal_data);

        let comp_event = ComponentStateChanged::new(
            trader_id,
            watched_component.inner(),
            Ustr::from("Strategy"),
            ComponentState::Running,
            IndexMap::new(),
            UUID4::new(),
            UnixNanos::from(2),
            UnixNanos::from(2),
        );

        let comp_topic = MessagingSwitchboard::component_state_changed_topic(watched_component);
        msgbus::publish_any(comp_topic, &comp_event);

        let queue_event = QueueStateChanged::new(
            trader_id,
            SystemChannel::DataEvents,
            QueueCondition::Backlogged,
            QueueState::Triggered,
            10,
            10,
            UUID4::new(),
            UnixNanos::from(3),
            UnixNanos::from(3),
        );

        let queue_topic =
            MessagingSwitchboard::queue_state_changed_topic(SystemChannel::DataEvents);
        msgbus::publish_any(queue_topic, &queue_event);

        let socket_event = SocketStateChanged::new(
            trader_id,
            watched_client,
            None,
            Ustr::from("ws"),
            SocketState::Disconnected,
            UUID4::new(),
            UnixNanos::from(4),
            UnixNanos::from(4),
        );

        let socket_topic = MessagingSwitchboard::socket_state_changed_topic(watched_client, "ws");
        msgbus::publish_any(socket_topic, &socket_event);

        assert_eq!(*signals.borrow(), vec!["42"]);
        assert_eq!(*component_states.borrow(), vec![ComponentState::Running]);
        assert_eq!(*queue_states.borrow(), vec![SystemChannel::DataEvents]);
        assert_eq!(*socket_states.borrow(), vec![SocketState::Disconnected]);

        // Unsubscribe stops further delivery
        {
            let mut registered = get_actor_unchecked::<RecordingSystemActor>(&actor_id.inner());
            registered.unsubscribe_signal(&signal_name);
            registered.unsubscribe_component_state(Some(watched_component));
            registered.unsubscribe_queue_state(Some(SystemChannel::DataEvents));
            registered.unsubscribe_socket_state(Some(watched_client), Some("ws"));
        }

        msgbus::publish_any(signal_topic, &signal_data);
        msgbus::publish_any(comp_topic, &comp_event);
        msgbus::publish_any(queue_topic, &queue_event);
        msgbus::publish_any(socket_topic, &socket_event);

        assert_eq!(signals.borrow().len(), 1);
        assert_eq!(component_states.borrow().len(), 1);
        assert_eq!(queue_states.borrow().len(), 1);
        assert_eq!(socket_states.borrow().len(), 1);
    }

    #[rstest]
    fn test_native_request_binding_preserves_response_handler_override() {
        #[derive(Debug)]
        struct CustomResponseActor {
            core: DataActorCore,
            custom_handler_used: Rc<RefCell<usize>>,
            group_responses: Vec<UUID4>,
        }

        impl DataActorNative for CustomResponseActor {
            fn core(&self) -> &DataActorCore {
                &self.core
            }

            fn core_mut(&mut self) -> &mut DataActorCore {
                &mut self.core
            }
        }

        impl DataActor for CustomResponseActor {
            fn on_data_response(&mut self, response: &DataResponseEnvelope) -> anyhow::Result<()> {
                self.group_responses.push(*response.correlation_id());
                Ok(())
            }

            fn response_handler(&self) -> TypedHandler<DataResponseEnvelope> {
                let count = self.custom_handler_used.clone();
                TypedHandler::from(move |_envelope: &DataResponseEnvelope| {
                    *count.borrow_mut() += 1;
                })
            }
        }

        let (endpoint_handler, commands): (_, TypedIntoMessageSavingHandler<DataCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("DataEngine.queue_execute")));
        msgbus::register_data_command_endpoint(
            MessagingSwitchboard::data_engine_queue_execute(),
            endpoint_handler,
        );

        let custom_handler_used = Rc::new(RefCell::new(0));

        let mut actor = CustomResponseActor {
            core: DataActorCore::new(DataActorConfig::default()),
            custom_handler_used: custom_handler_used.clone(),
            group_responses: Vec::new(),
        };

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        actor
            .core
            .register(TraderId::from("TRADER-REQ"), clock, cache)
            .unwrap();
        Component::initialize(&mut actor).unwrap();
        Component::start(&mut actor).unwrap();

        let quotes_id = actor
            .request_quotes(
                instruments()[0],
                None,
                None,
                None,
                Some(ClientId::from("BINANCE")),
                None,
            )
            .unwrap();
        let bars_id = actor
            .request_bars(
                bars()[0],
                None,
                None,
                None,
                Some(ClientId::from("BINANCE")),
                None,
            )
            .unwrap();
        let depth_id = actor
            .request_book_depth(
                instruments()[0],
                None,
                None,
                None,
                NonZeroUsize::new(10),
                Some(ClientId::from("BINANCE")),
                None,
            )
            .unwrap();

        for request_id in [quotes_id, bars_id, depth_id] {
            let registered_handler = msgbus::get_message_bus()
                .borrow()
                .get_response_handler(&request_id)
                .cloned()
                .expect("request should register custom response handler");

            let envelope = DataResponseEnvelope::terminal(request_id, None);
            registered_handler.handle(&envelope);
        }

        assert_eq!(commands.get_messages().len(), 3);
        assert_eq!(*custom_handler_used.borrow(), 3);

        // Complete a child natively so request_group drains immediately
        let completed_envelope = DataResponseEnvelope::terminal(quotes_id, None);
        actor.handle_response(&completed_envelope);
        let group_id = actor.request_group(vec![quotes_id], None).unwrap();
        assert_eq!(actor.group_responses, vec![quotes_id, group_id]);
    }
}
