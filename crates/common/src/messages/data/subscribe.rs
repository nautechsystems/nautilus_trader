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

use std::num::NonZeroUsize;

use nautilus_core::{
    Params, UUID4, UnixNanos,
    correctness::{CorrectnessError, CorrectnessResult, check_positive_u64},
};
use nautilus_model::{
    data::{
        BarType, DataType,
        option_chain::{OptionChainLegSource, OptionChainReference, StrikeRange},
    },
    enums::{BookType, GreeksConvention},
    identifiers::{ClientId, InstrumentId, OptionSeriesId, Venue},
};
use serde::{Deserialize, Serialize};

use super::{
    IntoBarTypes, IntoInstrumentIds, check_client_id_or_venue,
    identifiers::{
        deserialize_bar_types, deserialize_instrument_ids, single_bar_type, single_instrument_id,
    },
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeCustomData {
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub data_type: DataType,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeCustomData {
    /// Creates a new [`SubscribeCustomData`] instance.
    pub fn new(
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        data_type: DataType,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        check_client_id_or_venue(&client_id, &venue);

        Self {
            client_id,
            venue,
            data_type,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeInstrument {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeInstrument {
    /// Creates a new [`SubscribeInstrument`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            client_id,
            venue,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeInstruments {
    pub client_id: Option<ClientId>,
    pub venue: Venue,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeInstruments {
    /// Creates a new [`SubscribeInstruments`] instance.
    pub fn new(
        client_id: Option<ClientId>,
        venue: Venue,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        Self {
            client_id,
            venue,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeBookDeltas {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub book_type: BookType,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub depth: Option<NonZeroUsize>,
    pub managed: bool,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeBookDeltas {
    /// Creates a new [`SubscribeBookDeltas`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        book_type: BookType,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        depth: Option<NonZeroUsize>,
        managed: bool,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            book_type,
            client_id,
            venue,
            command_id,
            ts_init,
            depth,
            managed,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            book_type: self.book_type,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            depth: self.depth,
            managed: self.managed,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeBookDepth {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub book_type: BookType,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub depth: Option<NonZeroUsize>,
    pub managed: bool,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeBookDepth {
    /// Creates a new [`SubscribeBookDepth`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        book_type: BookType,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        depth: Option<NonZeroUsize>,
        managed: bool,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            book_type,
            client_id,
            venue,
            command_id,
            ts_init,
            depth,
            managed,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            book_type: self.book_type,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            depth: self.depth,
            managed: self.managed,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubscribeBookSnapshots {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub book_type: BookType,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub depth: Option<NonZeroUsize>,
    pub interval_ms: NonZeroUsize,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeBookSnapshots {
    /// Creates a new [`SubscribeBookSnapshots`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        book_type: BookType,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        depth: Option<NonZeroUsize>,
        interval_ms: NonZeroUsize,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            book_type,
            client_id,
            venue,
            command_id,
            ts_init,
            depth,
            interval_ms,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            book_type: self.book_type,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            depth: self.depth,
            interval_ms: self.interval_ms,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeQuotes {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeQuotes {
    /// Creates a new [`SubscribeQuotes`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            client_id,
            venue,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

/// Reports synchronous acceptance during a failed subscribe or unsubscribe operation.
///
/// `instrument_ids_accepted` and `bar_types_accepted` identify accepted members of the dispatched
/// command. Bar operations use full bar types. Unsubscribe acceptance means successful release;
/// venue acknowledgements arrive asynchronously.
#[derive(Debug, thiserror::Error)]
#[error("{source}")]
#[non_exhaustive]
pub struct SubscriptionError {
    pub instrument_ids_accepted: Vec<InstrumentId>,
    pub bar_types_accepted: Vec<BarType>,
    #[source]
    pub source: anyhow::Error,
}

impl SubscriptionError {
    /// Creates an error with the exact accepted instrument members.
    #[must_use]
    pub fn instruments(instrument_ids_accepted: Vec<InstrumentId>, source: anyhow::Error) -> Self {
        Self {
            instrument_ids_accepted,
            bar_types_accepted: Vec::new(),
            source,
        }
    }

    /// Creates an error with the exact accepted full bar types.
    #[must_use]
    pub fn bars(bar_types_accepted: Vec<BarType>, source: anyhow::Error) -> Self {
        Self {
            instrument_ids_accepted: Vec::new(),
            bar_types_accepted,
            source,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeTrades {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeTrades {
    /// Creates a new [`SubscribeTrades`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            client_id,
            venue,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeBars {
    #[serde(deserialize_with = "deserialize_bar_types")]
    pub bar_types: Vec<BarType>,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeBars {
    /// Creates a new [`SubscribeBars`] instance.
    ///
    /// Duplicate bar types are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The bar type list is empty.
    /// - Both client and venue are absent.
    pub fn new(
        bar_types: impl IntoBarTypes,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let bar_types = bar_types.into_bar_types().expect("invalid bar type list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            bar_types,
            client_id,
            venue,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied bar types with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the bar type list is empty.
    #[must_use]
    pub fn with_bar_types(&self, bar_types: impl IntoBarTypes) -> Self {
        let bar_types = bar_types.into_bar_types().expect("invalid bar type list");

        Self {
            bar_types,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the bar type for a single-bar-type adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one bar type.
    pub fn single_bar_type(&self) -> anyhow::Result<BarType> {
        single_bar_type(&self.bar_types, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeMarkPrices {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeMarkPrices {
    /// Creates a new [`SubscribeMarkPrices`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            client_id,
            venue,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeIndexPrices {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeIndexPrices {
    /// Creates a new [`SubscribeIndexPrices`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            client_id,
            venue,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeFundingRates {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeFundingRates {
    /// Creates a new [`SubscribeFundingRates`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            client_id,
            venue,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeInstrumentStatus {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeInstrumentStatus {
    /// Creates a new [`SubscribeInstrumentStatus`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            client_id,
            venue,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeOptionGreeks {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeOptionGreeks {
    /// Creates a new [`SubscribeOptionGreeks`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            client_id,
            venue,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.live", frozen)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.live")
)]
pub struct SubscribeInstrumentClose {
    #[serde(deserialize_with = "deserialize_instrument_ids")]
    pub instrument_ids: Vec<InstrumentId>,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
}

impl SubscribeInstrumentClose {
    /// Creates a new [`SubscribeInstrumentClose`] instance.
    ///
    /// Duplicate IDs are removed in first-occurrence order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - The identifier list is empty.
    /// - Both client and venue are absent.
    pub fn new(
        instrument_ids: impl IntoInstrumentIds,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        command_id: UUID4,
        ts_init: UnixNanos,
        correlation_id: Option<UUID4>,
        params: Option<Params>,
    ) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");
        check_client_id_or_venue(&client_id, &venue);

        Self {
            instrument_ids,
            client_id,
            venue,
            command_id,
            ts_init,
            correlation_id,
            params,
        }
    }

    /// Creates a command for the supplied IDs with the same routing and identity.
    ///
    /// # Panics
    ///
    /// Panics if the identifier list is empty.
    #[must_use]
    pub fn with_instrument_ids(&self, instrument_ids: impl IntoInstrumentIds) -> Self {
        let instrument_ids = instrument_ids
            .into_instrument_ids()
            .expect("invalid instrument identifier list");

        Self {
            instrument_ids,
            client_id: self.client_id,
            venue: self.venue,
            command_id: self.command_id,
            ts_init: self.ts_init,
            correlation_id: self.correlation_id,
            params: self.params.clone(),
        }
    }

    /// Returns the instrument ID for a single-instrument adapter path.
    ///
    /// # Errors
    ///
    /// Returns an error if the command does not contain exactly one instrument.
    pub fn single_instrument_id(&self) -> anyhow::Result<InstrumentId> {
        single_instrument_id(&self.instrument_ids, "subscription")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubscribeOptionChain {
    pub series_id: OptionSeriesId,
    pub strike_range: StrikeRange,
    pub snapshot_interval_ms: Option<u64>,
    pub command_id: UUID4,
    pub ts_init: UnixNanos,
    pub client_id: Option<ClientId>,
    pub venue: Option<Venue>,
    #[serde(default)]
    pub correlation_id: Option<UUID4>,
    pub params: Option<Params>,
    #[serde(default)]
    pub leg_source: OptionChainLegSource,
    #[serde(default)]
    pub atm_reference: Option<OptionChainReference>,
}

impl SubscribeOptionChain {
    const GREEKS_CONVENTION_PARAM: &'static str = "greeks_convention";

    /// Returns the subscription owner ID: `correlation_id` when set, otherwise `command_id`.
    #[must_use]
    pub fn owner_id(&self) -> UUID4 {
        self.correlation_id.unwrap_or(self.command_id)
    }

    // panics-doc-ok
    /// Creates a checked option-chain subscription command.
    ///
    /// # Errors
    ///
    /// Returns an error if the snapshot interval is zero or the Greeks convention parameter
    /// is invalid.
    ///
    /// # Panics
    ///
    /// Panics if both client and venue are absent.
    #[expect(
        clippy::too_many_arguments,
        reason = "constructor exposes the option chain subscription fields"
    )]
    pub fn new(
        series_id: OptionSeriesId,
        strike_range: StrikeRange,
        snapshot_interval_ms: Option<u64>,
        command_id: UUID4,
        ts_init: UnixNanos,
        client_id: Option<ClientId>,
        venue: Option<Venue>,
        params: Option<Params>,
    ) -> CorrectnessResult<Self> {
        check_client_id_or_venue(&client_id, &venue);

        if let Some(interval) = snapshot_interval_ms {
            check_positive_u64(interval, "snapshot_interval_ms")?;
        }

        let command = Self {
            series_id,
            strike_range,
            snapshot_interval_ms,
            command_id,
            ts_init,
            client_id,
            venue,
            correlation_id: None,
            params,
            leg_source: OptionChainLegSource::default(),
            atm_reference: None,
        };

        command.greeks_convention()?;
        Ok(command)
    }

    /// Returns the Greeks convention selected by this subscription.
    ///
    /// The `greeks_convention` parameter accepts case-insensitive `BLACK_SCHOLES` and
    /// `PRICE_ADJUSTED` strings. Black-Scholes is selected when the parameter is omitted
    /// or lists both conventions.
    ///
    /// # Errors
    ///
    /// Returns an error if the parameter is neither a supported convention string nor a
    /// nonempty array of supported convention strings.
    pub fn greeks_convention(&self) -> CorrectnessResult<GreeksConvention> {
        let default = GreeksConvention::default();

        let Some(value) = self
            .params
            .as_ref()
            .and_then(|p| p.get(Self::GREEKS_CONVENTION_PARAM))
        else {
            return Ok(default);
        };

        let invalid_value = || CorrectnessError::InvalidValue {
            param: Self::GREEKS_CONVENTION_PARAM.to_string(),
            value: value.to_string(),
            type_name: "Greeks convention",
        };

        let values = value
            .as_array()
            .map_or(std::slice::from_ref(value), Vec::as_slice);
        let mut selected = None;

        for value in values {
            let convention = value
                .as_str()
                .and_then(|name| name.parse::<GreeksConvention>().ok())
                .ok_or_else(invalid_value)?;

            if selected.is_none() || convention == default {
                selected = Some(convention);
            }
        }

        selected.ok_or_else(invalid_value)
    }

    /// Returns the parameters for acquiring the shared Greeks feed.
    ///
    /// The convention selects which events this chain consumes. If the chain
    /// opens the feed, it uses the data client's default convention coverage.
    #[must_use]
    pub fn greeks_feed_params(&self) -> Option<Params> {
        let params = self.params.as_ref()?;
        if !params.contains_key(Self::GREEKS_CONVENTION_PARAM) {
            return Some(params.clone());
        }

        let mut feed_params = params.to_shared_map();
        feed_params.shift_remove(Self::GREEKS_CONVENTION_PARAM);
        (!feed_params.is_empty()).then(|| Params::from_shared(feed_params))
    }
}

#[cfg(test)]
mod tests {
    use nautilus_model::{enums::PriceType, types::Price};
    use rstest::rstest;

    use super::*;
    use crate::messages::data::SubscribeCommand;

    #[rstest]
    #[case(None)]
    #[case(Some(1))]
    #[case(Some(250))]
    fn test_option_chain_command_preserves_valid_inputs(#[case] interval: Option<u64>) {
        let series_id = OptionSeriesId::new_derived(
            Venue::from("DERIBIT"),
            "BTC".into(),
            "USD".into(),
            UnixNanos::from(37),
        );
        let range = StrikeRange::Fixed(vec![Price::from("50000.00")]);
        let command_id = UUID4::new();
        let command = SubscribeOptionChain::new(
            series_id,
            range.clone(),
            interval,
            command_id,
            UnixNanos::from(19),
            Some(ClientId::from("SOURCE")),
            Some(Venue::from("DERIBIT")),
            None,
        )
        .unwrap();
        assert_eq!(command.series_id, series_id);
        assert_eq!(command.strike_range, range);
        assert_eq!(command.snapshot_interval_ms, interval);
        assert_eq!(command.command_id, command_id);
        assert_eq!(command.ts_init, UnixNanos::from(19));
        assert_eq!(command.client_id, Some(ClientId::from("SOURCE")));
        assert_eq!(command.venue, Some(Venue::from("DERIBIT")));
        assert_eq!(command.correlation_id, None);
        assert_eq!(command.params, None);
        assert_eq!(command.leg_source, OptionChainLegSource::Quotes);
        assert_eq!(command.atm_reference, None);

        let mut wire = serde_json::to_value(&command).unwrap();
        assert_eq!(
            wire.as_object_mut().unwrap().remove("leg_source"),
            Some(serde_json::json!("QUOTES"))
        );
        assert_eq!(
            wire.as_object_mut().unwrap().remove("atm_reference"),
            Some(serde_json::Value::Null)
        );
        let legacy: SubscribeOptionChain = serde_json::from_value(wire).unwrap();
        assert_eq!(legacy.leg_source, OptionChainLegSource::Quotes);
        assert_eq!(legacy.atm_reference, None);
    }

    #[rstest]
    #[case::price(OptionChainReference::Price {
        instrument_id: InstrumentId::from("BTC-INDEX.DERIBIT"),
        price_type: PriceType::Index,
    })]
    #[case::bar(OptionChainReference::Bar {
        bar_type: "BTC-INDEX.DERIBIT-1-MINUTE-INDEX-EXTERNAL".parse::<BarType>().unwrap(),
    })]
    fn test_option_chain_populated_sources_round_trip(#[case] reference: OptionChainReference) {
        let series_id = OptionSeriesId::new_derived(
            Venue::from("DERIBIT"),
            "BTC".into(),
            "USD".into(),
            UnixNanos::from(37),
        );
        let mut command = SubscribeOptionChain::new(
            series_id,
            StrikeRange::Fixed(vec![Price::from("50000.00")]),
            Some(250),
            UUID4::new(),
            UnixNanos::from(19),
            Some(ClientId::from("SOURCE")),
            Some(Venue::from("DERIBIT")),
            None,
        )
        .unwrap();
        command.leg_source = OptionChainLegSource::QuotesAndTrades;
        command.atm_reference = Some(reference);
        let command = SubscribeCommand::OptionChain(command);
        let json = serde_json::to_vec(&command).unwrap();
        let msgpack = rmp_serde::to_vec_named(&command).unwrap();

        for decoded in [
            serde_json::from_slice::<SubscribeCommand>(&json).unwrap(),
            rmp_serde::from_slice::<SubscribeCommand>(&msgpack).unwrap(),
        ] {
            let SubscribeCommand::OptionChain(decoded) = decoded else {
                panic!("expected an option-chain subscription");
            };

            assert_eq!(decoded.leg_source, OptionChainLegSource::QuotesAndTrades);
            assert_eq!(decoded.atm_reference, Some(reference));
        }
    }

    #[rstest]
    fn test_option_chain_command_rejects_zero_interval() {
        let series_id = OptionSeriesId::new_derived(
            Venue::from("DERIBIT"),
            "BTC".into(),
            "USD".into(),
            UnixNanos::from(37),
        );
        let error = SubscribeOptionChain::new(
            series_id,
            StrikeRange::Fixed(vec![]),
            Some(0),
            UUID4::new(),
            UnixNanos::from(19),
            None,
            Some(Venue::from("DERIBIT")),
            None,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid u64 for 'snapshot_interval_ms' not positive, was 0",
        );
    }

    #[rstest]
    #[case::unknown(serde_json::json!("INDEX_PRICE"))]
    #[case::wrong_type(serde_json::json!(7))]
    #[case::empty_list(serde_json::json!([]))]
    #[case::mixed_list(serde_json::json!(["BLACK_SCHOLES", "INDEX_PRICE"]))]
    fn test_option_chain_command_rejects_invalid_greeks_convention(
        #[case] value: serde_json::Value,
    ) {
        let venue = Venue::from("OKX");
        let error = SubscribeOptionChain::new(
            OptionSeriesId::new_derived(venue, "BTC".into(), "BTC".into(), UnixNanos::from(37)),
            StrikeRange::Fixed(vec![]),
            None,
            UUID4::new(),
            UnixNanos::from(19),
            None,
            Some(venue),
            Some(Params::new(
                [("greeks_convention".to_string(), value.clone())].into(),
            )),
        )
        .unwrap_err();

        assert_eq!(
            error,
            CorrectnessError::InvalidValue {
                param: "greeks_convention".to_string(),
                value: value.to_string(),
                type_name: "Greeks convention",
            },
        );
    }
}
