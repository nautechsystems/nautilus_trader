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

//! Backend bindings for identity, clock access, and streaming data in [`DataActor`](super::DataActor).
//!
//! - **Native actors** use the provided implementations.
//! - **Actors without a native core** implement the traits required by the facade methods they use.
//! - **Native wrappers** can call `subscribe_*_native` on a core to install handlers for the
//!   concrete registered actor type.

#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "the facade and core methods describe native errors and panics"
)]

use std::{fmt::Debug, num::NonZeroUsize};

use nautilus_core::Params;
use nautilus_model::{
    data::{
        DataType,
        option_chain::{OptionChainLegSource, OptionChainReference, OptionChainSlice, StrikeRange},
    },
    enums::BookType,
    identifiers::{ActorId, ClientId, OptionSeriesId, Venue},
};
#[cfg(feature = "defi")]
use nautilus_model::{defi::Blockchain, identifiers::InstrumentId};

use super::{DataActor, DataActorCore, DataActorNative, data_actor::deliver_actor};
#[cfg(feature = "defi")]
use crate::defi::switchboard::{
    get_defi_blocks_topic, get_defi_collect_topic, get_defi_flash_topic, get_defi_liquidity_topic,
    get_defi_pool_swaps_topic, get_defi_pool_topic,
};
use crate::{
    clock::ClockApi,
    messages::data::{IntoBarTypes, IntoInstrumentIds},
    msgbus::{
        ShareableMessageHandler, TypedHandler,
        switchboard::{get_instruments_pattern, get_option_chain_topic},
    },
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
    use nautilus_core::UnixNanos;
    use nautilus_model::{data::BarType, identifiers::InstrumentId};
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;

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
}
