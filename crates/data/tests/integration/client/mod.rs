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

//! Integration tests for data client adapter subscriptions, ownership, and requests.

mod batches;
mod engine;
mod requests;
mod subscriptions;

use std::{cell::RefCell, collections::BTreeSet, fmt::Display, num::NonZeroUsize, rc::Rc};

use nautilus_common::{
    cache::Cache,
    clock::VirtualClock,
    messages::data::{
        DataCommand, SubscribeBars, SubscribeBookDeltas, SubscribeBookDepth, SubscribeCommand,
        SubscribeCustomData, SubscribeFundingRates, SubscribeIndexPrices, SubscribeInstrument,
        SubscribeInstrumentClose, SubscribeInstrumentStatus, SubscribeInstruments,
        SubscribeMarkPrices, SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades,
        UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeBookDepth, UnsubscribeCommand,
        UnsubscribeCustomData, UnsubscribeFundingRates, UnsubscribeIndexPrices,
        UnsubscribeInstrument, UnsubscribeInstrumentClose, UnsubscribeInstrumentStatus,
        UnsubscribeInstruments, UnsubscribeMarkPrices, UnsubscribeOptionGreeks, UnsubscribeQuotes,
        UnsubscribeTrades,
    },
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_data::client::DataClientAdapter;
use nautilus_model::{
    data::{BarType, DataType},
    enums::BookType,
    identifiers::{ClientId, InstrumentId, Venue},
};
use serde_json::{Value, json};

use crate::common::mocks::{MockDataClient, MockSubscribeFailure};

#[derive(Clone, Copy, Debug)]
enum SubscriptionShape {
    Data,
    Instrument,
    Instruments,
    BookDeltas,
    BookDepth,
    Quotes,
    Trades,
    Bars,
    MarkPrices,
    IndexPrices,
    FundingRates,
    InstrumentStatus,
    InstrumentClose,
    OptionGreeks,
}

macro_rules! member_command {
    ($variant:path, $message:ident, $members:expr, $fields:expr) => {
        $variant($message::new(
            $members,
            $fields.client_id,
            Some($fields.venue),
            $fields.command_id,
            $fields.ts_init,
            $fields.correlation_id,
            $fields.params.clone(),
        ))
    };
}

impl SubscriptionShape {
    #[rustfmt::skip]
    fn subscribe(self, ids: &[InstrumentId], fields: &CommandFields) -> SubscribeCommand {
        let members = ids.to_vec();

        match self {
            Self::Data => SubscribeCommand::Data(SubscribeCustomData::new(
                fields.client_id,
                Some(fields.venue),
                data_type(ids[0]),
                fields.command_id,
                fields.ts_init,
                fields.correlation_id,
                fields.params.clone(),
            )),
            Self::Instruments => SubscribeCommand::Instruments(SubscribeInstruments::new(
                fields.client_id,
                ids[0].venue,
                fields.command_id,
                fields.ts_init,
                fields.correlation_id,
                fields.params.clone(),
            )),
            Self::BookDeltas => SubscribeCommand::BookDeltas(SubscribeBookDeltas::new(
                members,
                BookType::L2_MBP,
                fields.client_id,
                Some(fields.venue),
                fields.command_id,
                fields.ts_init,
                NonZeroUsize::new(7),
                true,
                fields.correlation_id,
                fields.params.clone(),
            )),
            Self::BookDepth => SubscribeCommand::BookDepth(SubscribeBookDepth::new(
                members,
                BookType::L2_MBP,
                fields.client_id,
                Some(fields.venue),
                fields.command_id,
                fields.ts_init,
                NonZeroUsize::new(7),
                true,
                fields.correlation_id,
                fields.params.clone(),
            )),
            Self::Instrument => member_command!(SubscribeCommand::Instrument, SubscribeInstrument, members, fields),
            Self::Quotes => member_command!(SubscribeCommand::Quotes, SubscribeQuotes, members, fields),
            Self::Trades => member_command!(SubscribeCommand::Trades, SubscribeTrades, members, fields),
            Self::Bars => member_command!(SubscribeCommand::Bars, SubscribeBars, bar_types(ids), fields),
            Self::MarkPrices => member_command!(SubscribeCommand::MarkPrices, SubscribeMarkPrices, members, fields),
            Self::IndexPrices => member_command!(SubscribeCommand::IndexPrices, SubscribeIndexPrices, members, fields),
            Self::FundingRates => member_command!(SubscribeCommand::FundingRates, SubscribeFundingRates, members, fields),
            Self::InstrumentStatus => member_command!(SubscribeCommand::InstrumentStatus, SubscribeInstrumentStatus, members, fields),
            Self::InstrumentClose => member_command!(SubscribeCommand::InstrumentClose, SubscribeInstrumentClose, members, fields),
            Self::OptionGreeks => member_command!(SubscribeCommand::OptionGreeks, SubscribeOptionGreeks, members, fields),
        }
    }

    #[rustfmt::skip]
    fn unsubscribe(self, ids: &[InstrumentId], fields: &CommandFields) -> UnsubscribeCommand {
        let members = ids.to_vec();

        match self {
            Self::Data => UnsubscribeCommand::Data(UnsubscribeCustomData::new(
                fields.client_id,
                Some(fields.venue),
                data_type(ids[0]),
                fields.command_id,
                fields.ts_init,
                fields.correlation_id,
                fields.params.clone(),
            )),
            Self::Instruments => UnsubscribeCommand::Instruments(UnsubscribeInstruments::new(
                fields.client_id,
                ids[0].venue,
                fields.command_id,
                fields.ts_init,
                fields.correlation_id,
                fields.params.clone(),
            )),
            Self::Instrument => member_command!(UnsubscribeCommand::Instrument, UnsubscribeInstrument, members, fields),
            Self::BookDeltas => member_command!(UnsubscribeCommand::BookDeltas, UnsubscribeBookDeltas, members, fields),
            Self::BookDepth => member_command!(UnsubscribeCommand::BookDepth, UnsubscribeBookDepth, members, fields),
            Self::Quotes => member_command!(UnsubscribeCommand::Quotes, UnsubscribeQuotes, members, fields),
            Self::Trades => member_command!(UnsubscribeCommand::Trades, UnsubscribeTrades, members, fields),
            Self::Bars => member_command!(UnsubscribeCommand::Bars, UnsubscribeBars, bar_types(ids), fields),
            Self::MarkPrices => member_command!(UnsubscribeCommand::MarkPrices, UnsubscribeMarkPrices, members, fields),
            Self::IndexPrices => member_command!(UnsubscribeCommand::IndexPrices, UnsubscribeIndexPrices, members, fields),
            Self::FundingRates => member_command!(UnsubscribeCommand::FundingRates, UnsubscribeFundingRates, members, fields),
            Self::InstrumentStatus => member_command!(UnsubscribeCommand::InstrumentStatus, UnsubscribeInstrumentStatus, members, fields),
            Self::InstrumentClose => member_command!(UnsubscribeCommand::InstrumentClose, UnsubscribeInstrumentClose, members, fields),
            Self::OptionGreeks => member_command!(UnsubscribeCommand::OptionGreeks, UnsubscribeOptionGreeks, members, fields),
        }
    }

    fn partial_failure(self, accepted: [InstrumentId; 3]) -> MockSubscribeFailure {
        match self {
            Self::Bars => MockSubscribeFailure::BarsPartial(accepted.map(bar_type)),
            _ => MockSubscribeFailure::InstrumentsPartial(accepted),
        }
    }

    fn members(self, ids: &[InstrumentId]) -> BTreeSet<String> {
        ids.iter()
            .map(|id| match self {
                Self::Data => self.label(data_type(*id)),
                Self::Instruments => self.label(id.venue),
                Self::Bars => self.label(bar_type(*id)),
                _ => self.label(id),
            })
            .collect()
    }

    fn label(self, member: impl Display) -> String {
        format!("{self:?}:{member}")
    }
}

#[derive(Clone)]
struct CommandFields {
    client_id: Option<ClientId>,
    venue: Venue,
    command_id: UUID4,
    ts_init: UnixNanos,
    correlation_id: Option<UUID4>,
    params: Option<Params>,
}

impl CommandFields {
    fn acquisition(ts_init: u64, route: u64) -> Self {
        Self {
            client_id: Some(client_id()),
            venue: Venue::from("SIM"),
            command_id: UUID4::new(),
            ts_init: UnixNanos::from(ts_init),
            correlation_id: Some(UUID4::new()),
            params: Some(Params::new([("route".to_string(), json!(route))].into())),
        }
    }

    // Routing that differs from every acquisition, so a release that forwards it is visible
    fn release(ts_init: u64) -> Self {
        Self {
            client_id: Some(ClientId::from("FALLBACK")),
            venue: Venue::from("OTHER"),
            ..Self::acquisition(ts_init, 0)
        }
    }

    fn released_by(&self, release: &Self) -> Self {
        Self {
            command_id: release.command_id,
            ts_init: release.ts_init,
            correlation_id: release.correlation_id,
            ..self.clone()
        }
    }
}

struct AdapterFixture {
    adapter: DataClientAdapter,
    commands: Rc<RefCell<Vec<DataCommand>>>,
}

impl AdapterFixture {
    fn new() -> Self {
        Self::with_client(|client| client)
    }

    fn with_client(configure: impl FnOnce(MockDataClient) -> MockDataClient) -> Self {
        let venue = Some(Venue::from("SIM"));
        let commands = Rc::new(RefCell::new(Vec::new()));

        let client = configure(MockDataClient::new_with_recorder(
            Rc::new(RefCell::new(VirtualClock::new())),
            Rc::new(RefCell::new(Cache::default())),
            client_id(),
            venue,
            Some(Rc::clone(&commands)),
        ));

        let adapter = DataClientAdapter::new(client_id(), venue, false, false, Box::new(client));

        Self { adapter, commands }
    }

    fn subscribe(
        &mut self,
        shape: SubscriptionShape,
        ids: &[InstrumentId],
        fields: &CommandFields,
    ) {
        self.adapter.execute_subscribe(shape.subscribe(ids, fields));
    }

    fn unsubscribe(
        &mut self,
        shape: SubscriptionShape,
        ids: &[InstrumentId],
        fields: &CommandFields,
    ) {
        self.adapter
            .execute_unsubscribe(&shape.unsubscribe(ids, fields));
    }

    fn tracked(&self) -> BTreeSet<String> {
        tracked_members(&self.adapter)
    }

    fn recorded(&self) -> Vec<Value> {
        recorded_commands(&self.commands)
    }
}

// Covers every subscription set, so a member tracked under the wrong shape is visible
fn tracked_members(adapter: &DataClientAdapter) -> BTreeSet<String> {
    let mut tracked = BTreeSet::new();

    tracked.extend(
        adapter
            .subscriptions_custom
            .iter()
            .map(|data_type| SubscriptionShape::Data.label(data_type)),
    );
    tracked.extend(
        adapter
            .subscriptions_instrument_venue
            .iter()
            .map(|venue| SubscriptionShape::Instruments.label(venue)),
    );
    tracked.extend(
        adapter
            .subscriptions_bars
            .iter()
            .map(|bar_type| SubscriptionShape::Bars.label(bar_type)),
    );

    for (shape, ids) in [
        (
            SubscriptionShape::Instrument,
            &adapter.subscriptions_instrument,
        ),
        (
            SubscriptionShape::BookDeltas,
            &adapter.subscriptions_book_deltas,
        ),
        (
            SubscriptionShape::BookDepth,
            &adapter.subscriptions_book_depth,
        ),
        (SubscriptionShape::Quotes, &adapter.subscriptions_quotes),
        (SubscriptionShape::Trades, &adapter.subscriptions_trades),
        (
            SubscriptionShape::MarkPrices,
            &adapter.subscriptions_mark_prices,
        ),
        (
            SubscriptionShape::IndexPrices,
            &adapter.subscriptions_index_prices,
        ),
        (
            SubscriptionShape::FundingRates,
            &adapter.subscriptions_funding_rates,
        ),
        (
            SubscriptionShape::InstrumentStatus,
            &adapter.subscriptions_instrument_status,
        ),
        (
            SubscriptionShape::InstrumentClose,
            &adapter.subscriptions_instrument_close,
        ),
        (
            SubscriptionShape::OptionGreeks,
            &adapter.subscriptions_option_greeks,
        ),
    ] {
        tracked.extend(ids.iter().map(|id| shape.label(id)));
    }

    tracked
}

fn recorded_commands(commands: &RefCell<Vec<DataCommand>>) -> Vec<Value> {
    commands.borrow().iter().map(command_json).collect()
}

// Command equality compares only the command ID, so tests compare serialized payloads
fn command_json(command: &DataCommand) -> Value {
    match command {
        DataCommand::Request(command) => json!({"Request": command}),
        DataCommand::Subscribe(command) => json!({"Subscribe": command}),
        DataCommand::Unsubscribe(command) => json!({"Unsubscribe": command}),
        _ => panic!("unexpected command {command:?}"),
    }
}

fn subscribe_json(shape: SubscriptionShape, ids: &[InstrumentId], fields: &CommandFields) -> Value {
    command_json(&DataCommand::Subscribe(shape.subscribe(ids, fields)))
}

fn unsubscribe_json(
    shape: SubscriptionShape,
    ids: &[InstrumentId],
    fields: &CommandFields,
) -> Value {
    command_json(&DataCommand::Unsubscribe(shape.unsubscribe(ids, fields)))
}

fn client_id() -> ClientId {
    ClientId::from("TEST-CLIENT")
}

fn first_id() -> InstrumentId {
    InstrumentId::from("AUD/USD.SIM")
}

fn second_id() -> InstrumentId {
    InstrumentId::from("EUR/USD.SIM")
}

fn third_id() -> InstrumentId {
    InstrumentId::from("GBP/USD.SIM")
}

fn data_type(id: InstrumentId) -> DataType {
    DataType::new(&id.to_string(), None, None)
}

fn bar_types(ids: &[InstrumentId]) -> Vec<BarType> {
    ids.iter().copied().map(bar_type).collect()
}

// Bar types on a venue share one instrument, so only the full bar type tells members apart
fn bar_type(id: InstrumentId) -> BarType {
    let step = match id.symbol.as_str() {
        "AUD/USD" => 1,
        "EUR/USD" => 5,
        "GBP/USD" => 15,
        _ => 30,
    };

    BarType::from(format!("AUD/USD.{}-{step}-MINUTE-LAST-EXTERNAL", id.venue).as_str())
}
