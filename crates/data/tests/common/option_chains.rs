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

use std::collections::HashMap;

use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{
        QuoteTick,
        greeks::OptionGreekValues,
        option_chain::{OptionGreeks, StrikeRange},
    },
    enums::OptionKind,
    identifiers::{InstrumentId, OptionSeriesId, Venue},
    types::{Price, Quantity},
};
use ustr::Ustr;

use super::{AtmTracker, OptionChainAggregator};

pub(super) fn make_series_id() -> OptionSeriesId {
    OptionSeriesId::new_derived(
        Venue::new("DERIBIT"),
        Ustr::from("BTC"),
        Ustr::from("BTC"),
        UnixNanos::from(1_700_000_000_000_000_000_u64),
    )
}

pub(super) fn option_id(strike: i64, kind: OptionKind) -> InstrumentId {
    let suffix = match kind {
        OptionKind::Call => "C",
        OptionKind::Put => "P",
    };

    InstrumentId::from(format!("BTC-20240101-{strike}-{suffix}.DERIBIT"))
}

pub(super) fn instruments(strikes: &[i64]) -> HashMap<InstrumentId, (Price, OptionKind)> {
    let mut instruments = HashMap::new();

    for &strike in strikes {
        let price = Price::from(strike.to_string());
        for kind in [OptionKind::Call, OptionKind::Put] {
            instruments.insert(option_id(strike, kind), (price, kind));
        }
    }

    instruments
}

pub(super) fn assert_instruments(mut actual: Vec<InstrumentId>, strikes: &[i64]) {
    let mut expected: Vec<_> = instruments(strikes).into_keys().collect();
    expected.sort_unstable();
    actual.sort_unstable();
    assert_eq!(actual, expected);
}

pub(super) fn make_aggregator() -> (OptionChainAggregator, InstrumentId, InstrumentId) {
    let agg = OptionChainAggregator::new(
        make_series_id(),
        StrikeRange::Fixed(vec![Price::from("50000")]),
        AtmTracker::new(),
        instruments(&[50000]),
    );

    (
        agg,
        option_id(50000, OptionKind::Call),
        option_id(50000, OptionKind::Put),
    )
}

pub(super) fn make_multi_strike_aggregator() -> OptionChainAggregator {
    OptionChainAggregator::new(
        make_series_id(),
        StrikeRange::AtmRelative {
            strikes_above: 1,
            strikes_below: 1,
        },
        AtmTracker::new(),
        instruments(&[45000, 47500, 50000, 52500, 55000]),
    )
}

pub(super) fn make_call_aggregator() -> OptionChainAggregator {
    let catalog = [47500, 50000, 52500]
        .into_iter()
        .map(|strike| {
            let id = option_id(strike, OptionKind::Call);
            (id, (Price::from(strike.to_string()), OptionKind::Call))
        })
        .collect();

    OptionChainAggregator::new(
        make_series_id(),
        StrikeRange::AtmRelative {
            strikes_above: 1,
            strikes_below: 1,
        },
        AtmTracker::new(),
        catalog,
    )
}

pub(super) fn make_delta_aggregator(
    strikes: &[i64],
    target: f64,
    tolerance: f64,
) -> OptionChainAggregator {
    OptionChainAggregator::new(
        make_series_id(),
        StrikeRange::Delta { target, tolerance },
        AtmTracker::new(),
        instruments(strikes),
    )
}

pub(super) fn make_quote(instrument_id: InstrumentId, bid: &str, ask: &str) -> QuoteTick {
    QuoteTick::new(
        instrument_id,
        Price::from(bid),
        Price::from(ask),
        Quantity::from("1.0"),
        Quantity::from("2.0"),
        UnixNanos::from(1_u64),
        UnixNanos::from(1_u64),
    )
}

pub(super) fn set_atm_via_greeks(agg: &mut OptionChainAggregator, price: f64) {
    let greeks = OptionGreeks {
        instrument_id: option_id(50000, OptionKind::Call),
        underlying_price: Some(price),
        ..Default::default()
    };

    assert!(agg.atm_tracker_mut().update_from_option_greeks(&greeks));
}

pub(super) fn apply_initial_rebalance(agg: &mut OptionChainAggregator, now: UnixNanos) {
    set_atm_via_greeks(agg, 50000.0);
    let initial = agg.check_rebalance(now).unwrap();
    agg.apply_rebalance(&initial, now);
}

pub(super) fn feed_quote_and_greeks(
    agg: &mut OptionChainAggregator,
    strike: i64,
    kind: OptionKind,
    delta: f64,
) {
    let id = option_id(strike, kind);
    let quote = make_quote(id, "100.00", "101.00");
    agg.update_quote(&quote);
    agg.update_greeks(&OptionGreeks {
        instrument_id: id,
        greeks: OptionGreekValues {
            delta,
            ..Default::default()
        },
        ..Default::default()
    });
}
