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

use jiff::Timestamp;
use nautilus_common::messages::data::{
    DataCommand, RequestBars, RequestBookDepth, RequestBookSnapshot, RequestCommand,
    RequestCustomData, RequestFundingRates, RequestInstrument, RequestInstruments,
    RequestOptionChainReferencePrice, RequestQuotes, RequestTrades,
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_data::client::DataClientAdapter;
use nautilus_model::identifiers::{ClientId, OptionSeriesId, Venue};
use rstest::rstest;
use serde_json::json;

use super::{AdapterFixture, bar_type, command_json, data_type, first_id};

#[rstest]
#[case::data(RequestCommand::Data(RequestCustomData::new(
    client_id(),
    data_type(first_id()),
    Some(start()),
    Some(end()),
    limit(),
    UUID4::new(),
    UnixNanos::from(11),
    Some(params()),
)))]
#[case::instrument(RequestCommand::Instrument(RequestInstrument::new(
    first_id(),
    Some(start()),
    Some(end()),
    Some(client_id()),
    UUID4::new(),
    UnixNanos::from(11),
    Some(params()),
)))]
#[case::instruments(RequestCommand::Instruments(RequestInstruments::new(
    Some(start()),
    Some(end()),
    Some(client_id()),
    Some(Venue::from("OTHER")),
    UUID4::new(),
    UnixNanos::from(11),
    Some(params()),
)))]
#[case::book_snapshot(RequestCommand::BookSnapshot(RequestBookSnapshot::new(
    first_id(),
    depth(),
    Some(client_id()),
    UUID4::new(),
    UnixNanos::from(11),
    Some(params()),
)))]
#[case::book_depth(RequestCommand::BookDepth(RequestBookDepth::new(
    first_id(),
    Some(start()),
    Some(end()),
    limit(),
    depth(),
    Some(client_id()),
    UUID4::new(),
    UnixNanos::from(11),
    Some(params()),
)))]
#[case::quotes(RequestCommand::Quotes(RequestQuotes::new(
    first_id(),
    Some(start()),
    Some(end()),
    limit(),
    Some(client_id()),
    UUID4::new(),
    UnixNanos::from(11),
    Some(params()),
)))]
#[case::trades(RequestCommand::Trades(RequestTrades::new(
    first_id(),
    Some(start()),
    Some(end()),
    limit(),
    Some(client_id()),
    UUID4::new(),
    UnixNanos::from(11),
    Some(params()),
)))]
#[case::funding_rates(RequestCommand::FundingRates(RequestFundingRates::new(
    first_id(),
    Some(start()),
    Some(end()),
    limit(),
    Some(client_id()),
    UUID4::new(),
    UnixNanos::from(11),
    Some(params()),
)))]
#[case::option_chain_reference_price(RequestCommand::OptionChainReferencePrice(
    RequestOptionChainReferencePrice::new(
        OptionSeriesId::new_derived(
            Venue::from("DERIBIT"),
            "BTC".into(),
            "BTC".into(),
            UnixNanos::from(300),
        ),
        first_id(),
        Some(client_id()),
        UUID4::new(),
        UnixNanos::from(11),
        Some(params()),
    )
))]
#[case::bars(RequestCommand::Bars(RequestBars::new(
    bar_type(first_id()),
    Some(start()),
    Some(end()),
    limit(),
    Some(client_id()),
    UUID4::new(),
    UnixNanos::from(11),
    Some(params()),
)))]
fn test_request_forwards_payload_to_client(#[case] request: RequestCommand) {
    let fixture = AdapterFixture::new();

    dispatch(&fixture.adapter, request.clone()).unwrap();

    assert_eq!(
        fixture.recorded(),
        vec![command_json(&DataCommand::Request(request))]
    );
}

fn dispatch(adapter: &DataClientAdapter, request: RequestCommand) -> anyhow::Result<()> {
    match request {
        RequestCommand::Data(request) => adapter.request_data(request),
        RequestCommand::Instrument(request) => adapter.request_instrument(request),
        RequestCommand::Instruments(request) => adapter.request_instruments(request),
        RequestCommand::BookSnapshot(request) => adapter.request_book_snapshot(request),
        RequestCommand::BookDepth(request) => adapter.request_book_depth(request),
        RequestCommand::Quotes(request) => adapter.request_quotes(request),
        RequestCommand::Trades(request) => adapter.request_trades(request),
        RequestCommand::FundingRates(request) => adapter.request_funding_rates(request),
        RequestCommand::OptionChainReferencePrice(request) => {
            adapter.request_option_chain_reference_price(request)
        }
        RequestCommand::Bars(request) => adapter.request_bars(request),
        RequestCommand::BookDeltas(_) | RequestCommand::Join(_) => {
            anyhow::bail!("adapter has no method for {request:?}")
        }
    }
}

fn client_id() -> ClientId {
    ClientId::from("REQUEST-CLIENT")
}

fn start() -> Timestamp {
    Timestamp::from_second(100).unwrap()
}

fn end() -> Timestamp {
    Timestamp::from_second(200).unwrap()
}

fn limit() -> Option<NonZeroUsize> {
    NonZeroUsize::new(23)
}

fn depth() -> Option<NonZeroUsize> {
    NonZeroUsize::new(7)
}

fn params() -> Params {
    Params::new([("route".to_string(), json!(37))].into())
}
