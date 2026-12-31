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

use std::collections::HashMap;

use nautilus_core::UnixNanos;
use nautilus_data::option_chains::{AtmTracker, OptionChainAggregator};
use nautilus_model::{
    data::option_chain::StrikeRange, enums::OptionKind, identifiers::InstrumentId, types::Price,
};
use rstest::rstest;

use super::fixtures::{
    apply_initial_rebalance, assert_instruments, instruments, make_aggregator,
    make_call_aggregator, make_multi_strike_aggregator, make_quote, make_series_id, option_id,
    set_atm_via_greeks,
};

#[rstest]
fn test_check_rebalance_fixed_always_none(#[values(false, true)] with_atm: bool) {
    let (mut agg, _, _) = make_aggregator();
    if with_atm {
        set_atm_via_greeks(&mut agg, 50000.0);
    }

    assert_eq!(agg.check_rebalance(1.into()), None);
}

#[rstest]
fn test_check_rebalance_detects_atm_shift() {
    let mut agg = make_multi_strike_aggregator();
    let catalog = instruments(&[45000, 47500, 50000, 52500, 55000]);
    let start = UnixNanos::from(1);
    let after_cooldown = UnixNanos::from(5_000_000_001_u64);

    assert!(agg.instrument_ids().is_empty());
    assert_instruments(
        agg.all_instrument_ids(),
        &[45000, 47500, 50000, 52500, 55000],
    );
    assert_eq!(agg.check_rebalance(start), None);

    set_atm_via_greeks(&mut agg, 50000.0);
    let initial = agg.check_rebalance(start).unwrap();
    agg.apply_rebalance(&initial, start);
    assert_instruments(initial.add, &[47500, 50000, 52500]);
    assert!(initial.remove.is_empty());
    assert_instruments(agg.instrument_ids(), &[47500, 50000, 52500]);
    assert_eq!(agg.instruments(), &catalog);

    set_atm_via_greeks(&mut agg, 55000.0);
    let shift = agg.check_rebalance(after_cooldown).unwrap();
    agg.apply_rebalance(&shift, after_cooldown);
    assert_instruments(shift.add, &[55000]);
    assert_instruments(shift.remove, &[47500, 50000]);
    assert_instruments(agg.instrument_ids(), &[52500, 55000]);
    assert_eq!(agg.instruments(), &catalog);
}

#[rstest]
fn test_add_instrument_available_for_rebalance() {
    let mut agg = make_multi_strike_aggregator();
    apply_initial_rebalance(&mut agg, 1.into());
    assert_instruments(agg.instrument_ids(), &[47500, 50000, 52500]);

    let id = option_id(57500, OptionKind::Call);
    assert!(agg.add_instrument(id, Price::from("57500"), OptionKind::Call));
    assert!(!agg.active_ids().contains(&id));

    set_atm_via_greeks(&mut agg, 57500.0);
    let now = UnixNanos::from(6_000_000_000_u64);
    let action = agg.check_rebalance(now).unwrap();
    agg.apply_rebalance(&action, now);

    assert!(action.add.contains(&id));
    assert!(agg.active_ids().contains(&id));
}

#[rstest]
#[case::just_before(4_999_999_999, false)]
#[case::at_boundary(5_000_000_000, true)]
#[case::before(1_000_000_000, false)]
#[case::after(6_000_000_000, true)]
fn test_rebalance_cooldown(#[case] elapsed: u64, #[case] allowed: bool) {
    let mut agg = make_multi_strike_aggregator();
    let start = UnixNanos::from(10_000_000_000_u64);
    set_atm_via_greeks(&mut agg, 50000.0);
    let initial = agg.check_rebalance(start).unwrap();
    agg.apply_rebalance(&initial, start);
    set_atm_via_greeks(&mut agg, 55000.0);

    let now = UnixNanos::from(start.as_u64() + elapsed);
    assert_eq!(agg.check_rebalance(now).is_some(), allowed);
}

#[rstest]
#[case::below_midpoint(51000.0, None)]
#[case::just_below_upward_threshold(51499.99, None)]
#[case::at_upward_threshold(51500.0, Some(47500))]
#[case::above_upward_threshold(52000.0, Some(47500))]
#[case::just_above_downward_threshold(48500.01, None)]
#[case::at_downward_threshold(48500.0, Some(52500))]
fn test_hysteresis(#[case] forward: f64, #[case] removed: Option<i64>) {
    let mut agg = make_call_aggregator();
    apply_initial_rebalance(&mut agg, 1.into());
    set_atm_via_greeks(&mut agg, forward);
    let action = agg.check_rebalance(6_000_000_000_u64.into());
    if let Some(strike) = removed {
        let action = action.unwrap();
        assert!(action.add.is_empty());
        assert_eq!(action.remove, [option_id(strike, OptionKind::Call)]);
    } else {
        assert_eq!(action, None);
    }
}

#[rstest]
fn test_hysteresis_exact_strike_gap_boundary() {
    let lower = Price::from("9007199253.999000000");
    let upper = Price::from("9007199253.999002800");
    let blocked = Price::from("9007199253.999001673");
    let allowed = Price::from("9007199253.999001680");
    let mut instruments = HashMap::new();
    instruments.insert(
        InstrumentId::from("BTC-LOW-C.DERIBIT"),
        (lower, OptionKind::Call),
    );
    instruments.insert(
        InstrumentId::from("BTC-HIGH-C.DERIBIT"),
        (upper, OptionKind::Call),
    );
    let mut tracker = AtmTracker::new();
    tracker.set_initial_price(lower);

    let mut agg = OptionChainAggregator::new(
        make_series_id(),
        StrikeRange::AtmRelative {
            strikes_above: 0,
            strikes_below: 0,
        },
        tracker,
        instruments,
    );

    agg.atm_tracker_mut().set_initial_price(blocked);
    assert!(agg.check_rebalance(1.into()).is_none());

    agg.atm_tracker_mut().set_initial_price(allowed);
    assert!(agg.check_rebalance(1.into()).is_some());
}

#[rstest]
#[case::same_nearest_strike(51000.0, "50000")]
#[case::new_nearest_strike(51499.99, "52500")]
fn test_snapshot_retains_buffered_data_during_hysteresis_window(
    #[case] forward: f64,
    #[case] nearest: &str,
) {
    let mut agg = make_call_aggregator();
    apply_initial_rebalance(&mut agg, 1.into());
    assert_eq!(agg.instrument_ids().len(), 3);

    let quotes = [
        (47500, "3000.00", "3100.00"),
        (50000, "1500.00", "1600.00"),
        (52500, "500.00", "600.00"),
    ]
    .map(|(strike, bid, ask)| {
        let id = option_id(strike, OptionKind::Call);
        (Price::from(strike.to_string()), make_quote(id, bid, ask))
    });

    for (_, quote) in &quotes {
        agg.update_quote(quote);
    }

    set_atm_via_greeks(&mut agg, forward);
    let now = UnixNanos::from(6_000_000_000_u64);
    assert_eq!(agg.check_rebalance(now), None);
    let slice = agg.snapshot(now);
    assert_eq!(slice.atm_strike, Some(Price::from(nearest)));
    assert_eq!(slice.call_count(), 3);

    for (strike, quote) in quotes {
        assert_eq!(slice.get_call_quote(&strike), Some(&quote));
    }
}
