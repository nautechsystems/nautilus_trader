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

use nautilus_core::{DurationNanos, UnixNanos};
use nautilus_data::option_chains::{AtmTracker, OptionChainAggregator};
use nautilus_model::{
    data::{
        QuoteTick,
        greeks::OptionGreekValues,
        option_chain::{OptionGreeks, StrikeRange},
    },
    enums::OptionKind,
    identifiers::InstrumentId,
    types::Price,
};
use rstest::rstest;

use super::fixtures::{make_aggregator, make_quote, make_series_id};

#[rstest]
fn test_find_closest_strike_preserves_subprecision_atm() {
    let mut atm = Price::from("100.75");
    atm.precision = 0;
    assert_eq!(
        snapshot_atm([Price::from("100"), Price::from("101")], atm),
        Some(Price::from("101"))
    );
}

#[rstest]
fn test_find_closest_strike_prefers_exact_high_value_match() {
    let collapsed = Price::from("9007199253.999000000");
    let atm = Price::from("9007199253.999000001");
    assert_eq!(collapsed.as_f64(), atm.as_f64());
    assert_eq!(snapshot_atm([collapsed, atm], atm), Some(atm));
}

fn snapshot_atm(strikes: [Price; 2], atm: Price) -> Option<Price> {
    let instruments = ["BTC-LOW-C.DERIBIT", "BTC-HIGH-C.DERIBIT"]
        .into_iter()
        .zip(strikes)
        .map(|(id, strike)| (InstrumentId::from(id), (strike, OptionKind::Call)))
        .collect();
    let mut tracker = AtmTracker::new();
    tracker.set_initial_price(atm);

    let agg = OptionChainAggregator::new(
        make_series_id(),
        StrikeRange::Fixed(strikes.to_vec()),
        tracker,
        instruments,
    );

    agg.snapshot(1.into()).atm_strike
}

#[rstest]
fn test_aggregator_instrument_ids() {
    let (agg, call_id, put_id) = make_aggregator();
    let ids = agg.instrument_ids();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&call_id));
    assert!(ids.contains(&put_id));
}

#[rstest]
fn test_aggregator_snapshot_preserves_state() {
    let (mut agg, call_id, _) = make_aggregator();
    let quote = make_quote(call_id, "100.00", "101.00");
    agg.update_quote(&quote);

    for ts_init in [100, 200] {
        let slice = agg.snapshot(UnixNanos::from(ts_init));
        assert_eq!(slice.series_id, make_series_id());
        assert_eq!(slice.atm_strike, None);
        assert_eq!(slice.ts_event, quote.ts_event);
        assert_eq!(slice.ts_init, UnixNanos::from(ts_init));
        assert_eq!(slice.call_count(), 1);
        assert!(slice.puts.is_empty());
        let data = slice.get_call(&Price::from("50000")).unwrap();
        assert_eq!(data.quote, Some(quote));
        assert_eq!(data.trade, None);
        assert_eq!(data.greeks, None);
        assert!(!agg.is_buffer_empty());
    }
}

#[rstest]
fn test_aggregator_ignores_unknown_instrument() {
    let (mut agg, _, _) = make_aggregator();
    let unknown_id = InstrumentId::from("ETH-20240101-3000-C.DERIBIT");
    let quote = make_quote(unknown_id, "100.00", "101.00");
    agg.update_quote(&quote);
    agg.update_greeks(&OptionGreeks {
        instrument_id: unknown_id,
        ts_event: 2.into(),
        ..Default::default()
    });

    assert!(agg.is_buffer_empty());
    assert_eq!(agg.snapshot(3.into()).ts_event, UnixNanos::default());
}

#[rstest]
#[case::newer_put(800, 500)]
#[case::older_put(500, 800)]
fn test_snapshot_ts_event_reflects_max_quote_timestamp(
    #[case] put_time: u64,
    #[case] call_time: u64,
) {
    let (mut agg, call_id, put_id) = make_aggregator();

    let call = QuoteTick {
        ts_event: call_time.into(),
        ts_init: 850.into(),
        ..make_quote(call_id, "100.00", "101.00")
    };

    let put = QuoteTick {
        ts_event: put_time.into(),
        ts_init: 900.into(),
        ..make_quote(put_id, "50.00", "51.00")
    };

    agg.update_quote(&call);
    agg.update_quote(&put);
    let slice = agg.snapshot(1000.into());
    let strike = Price::from("50000");

    assert_eq!(slice.get_call_quote(&strike), Some(&call));
    assert_eq!(slice.get_put_quote(&strike), Some(&put));
    assert_eq!(slice.ts_event, UnixNanos::from(800));
    assert_eq!(slice.ts_init, UnixNanos::from(1000));
}

#[rstest]
fn test_snapshot_event_time_after_greeks() {
    let (mut agg, call_id, _) = make_aggregator();
    let quote = make_quote(call_id, "100.00", "101.00");

    let greeks = OptionGreeks {
        instrument_id: call_id,
        greeks: OptionGreekValues {
            delta: 0.55,
            ..Default::default()
        },
        ts_event: 2.into(),
        ts_init: 3.into(),
        ..Default::default()
    };

    agg.update_quote(&quote);
    agg.update_greeks(&greeks);

    let slice = agg.snapshot(4.into());
    let strike = Price::from("50000");
    assert_eq!(slice.get_call_quote(&strike), Some(&quote));
    assert_eq!(slice.get_call_greeks(&strike), Some(&greeks));
    assert_eq!(slice.ts_event, greeks.ts_event);
    assert_eq!(slice.ts_init, UnixNanos::from(4));
}

#[rstest]
fn test_snapshot_event_time_without_market_data() {
    let (agg, _, _) = make_aggregator();
    let slice = agg.snapshot(UnixNanos::from(1000_u64));

    assert!(slice.is_empty());
    assert_eq!(slice.ts_event, UnixNanos::from(0));
    assert_eq!(slice.ts_init, UnixNanos::from(1000));
}

#[rstest]
fn test_add_instrument_already_known() {
    let (mut agg, call_id, _) = make_aggregator();
    let catalog = agg.instruments().clone();
    let active = agg.active_ids().clone();
    assert!(!agg.add_instrument(call_id, Price::from("50000"), OptionKind::Call));
    assert!(!agg.add_instrument(call_id, Price::from("60000"), OptionKind::Put));
    assert_eq!(agg.instruments(), &catalog);
    assert_eq!(agg.active_ids(), &active);
}

#[rstest]
#[case::active("BTC-20240101-50000-C2.DERIBIT", "50000", true)]
#[case::outside("BTC-20240101-60000-C.DERIBIT", "60000", false)]
fn test_add_instrument_fixed_range(#[case] id: &str, #[case] strike: &str, #[case] active: bool) {
    let (mut agg, _, _) = make_aggregator();
    let id = InstrumentId::from(id);
    let strike = Price::from(strike);

    assert!(agg.add_instrument(id, strike, OptionKind::Call));
    assert_eq!(agg.instruments().len(), 3);
    assert_eq!(agg.instruments()[&id], (strike, OptionKind::Call));
    assert_eq!(agg.active_ids().contains(&id), active);
}

#[rstest]
fn test_remove_instrument_from_catalog() {
    let (mut agg, call_id, put_id) = make_aggregator();
    let quote = make_quote(call_id, "100.00", "101.00");
    agg.update_quote(&quote);
    assert!(!agg.is_catalog_empty());
    assert_eq!(agg.instruments().len(), 2);
    assert_eq!(
        agg.snapshot(2.into()).get_call_quote(&Price::from("50000")),
        Some(&quote)
    );

    assert!(agg.remove_instrument(&call_id));
    assert_eq!(agg.instruments().len(), 1);
    assert!(!agg.is_catalog_empty());
    assert!(agg.instruments().contains_key(&put_id));
    assert_eq!(agg.instrument_ids(), [put_id]);
    assert!(agg.is_buffer_empty());

    assert!(agg.remove_instrument(&put_id));
    assert!(agg.is_catalog_empty());
    assert!(agg.active_ids().is_empty());
}

#[rstest]
fn test_remove_instrument_preserves_sibling_buffer() {
    let (mut agg, call_id, _) = make_aggregator();
    let sibling_id = InstrumentId::from("BTC-20240101-50000-C2.DERIBIT");
    let strike = Price::from("50000");
    assert!(agg.add_instrument(sibling_id, strike, OptionKind::Call));
    let quote = make_quote(call_id, "100.00", "101.00");
    agg.update_quote(&quote);
    assert_eq!(agg.snapshot(2.into()).get_call_quote(&strike), Some(&quote));

    assert!(agg.remove_instrument(&call_id));
    let slice = agg.snapshot(3.into());
    assert_eq!(slice.call_count(), 1);
    assert_eq!(slice.get_call_quote(&strike), Some(&quote));
    assert!(agg.instruments().contains_key(&sibling_id));
}

#[rstest]
fn test_remove_instrument_unknown_noop() {
    let (mut agg, _, _) = make_aggregator();
    let unknown = InstrumentId::from("ETH-20240101-3000-C.DERIBIT");
    let catalog = agg.instruments().clone();
    let active = agg.active_ids().clone();

    assert!(!agg.remove_instrument(&unknown));
    assert_eq!(agg.instruments(), &catalog);
    assert_eq!(agg.active_ids(), &active);
}

#[rstest]
fn test_expired_quote_is_dropped() {
    let (mut agg, call_id, _) = make_aggregator();
    let expiry = make_series_id().expiration_ns;

    let quote = QuoteTick {
        ts_event: expiry,
        ts_init: expiry,
        ..make_quote(call_id, "100.00", "101.00")
    };

    agg.update_quote(&quote);
    assert!(agg.is_buffer_empty());
    assert_eq!(agg.snapshot(expiry).ts_event, UnixNanos::default());

    let before = QuoteTick {
        ts_event: expiry - DurationNanos::new(1),
        ..quote
    };

    agg.update_quote(&before);
    assert_eq!(
        agg.snapshot(expiry).get_call_quote(&Price::from("50000")),
        Some(&before)
    );
}

#[rstest]
fn test_expired_greeks_are_dropped() {
    let (mut agg, call_id, _) = make_aggregator();
    let quote = make_quote(call_id, "100.00", "101.00");
    agg.update_quote(&quote);
    let expiry = make_series_id().expiration_ns;

    let greeks = OptionGreeks {
        instrument_id: call_id,
        ts_event: expiry,
        greeks: OptionGreekValues {
            delta: 0.55,
            ..Default::default()
        },
        ..Default::default()
    };

    agg.update_greeks(&greeks);

    let slice = agg.snapshot(expiry);
    let entry = slice.get_call(&Price::from("50000")).unwrap();
    assert_eq!(entry.quote, Some(quote));
    assert_eq!(entry.greeks, None);
    assert_eq!(slice.ts_event, quote.ts_event);
}
