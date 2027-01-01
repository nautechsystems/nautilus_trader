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

use std::collections::HashSet;

use nautilus_model::{enums::OptionKind, types::Price};
use rstest::rstest;

use super::fixtures::{
    feed_quote_and_greeks, make_delta_aggregator, make_quote, option_id, set_atm_via_greeks,
};

#[rstest]
#[case::exact(0.30, 0.30, 0.03, true)]
#[case::negative(-0.30, 0.30, 0.03, true)]
#[case::inside_lower(0.28, 0.30, 0.03, true)]
#[case::inside_upper(0.32, 0.30, 0.03, true)]
#[case::below(0.20, 0.30, 0.03, false)]
#[case::above(0.40, 0.30, 0.03, false)]
#[case::lower_boundary(0.125, 0.25, 0.125, true)]
#[case::upper_boundary(-0.375, 0.25, 0.125, true)]
fn test_delta_within_band(
    #[case] delta: f64,
    #[case] target: f64,
    #[case] tolerance: f64,
    #[case] expected: bool,
) {
    let mut agg = make_delta_aggregator(&[45000, 50000, 55000], target, tolerance);
    set_atm_via_greeks(&mut agg, 50000.0);
    agg.recompute_active_set();

    // The middle strike always matches, so the fallback cannot mask an excluded leg.
    for (strike, call_delta) in [(45000, delta), (50000, target), (55000, 0.9)] {
        feed_quote_and_greeks(&mut agg, strike, OptionKind::Call, call_delta);
        feed_quote_and_greeks(&mut agg, strike, OptionKind::Put, -0.8);
    }

    let slice = agg.snapshot(1.into());

    let strikes = if expected {
        vec![Price::from("45000"), Price::from("50000")]
    } else {
        vec![Price::from("50000")]
    };

    assert_eq!(slice.strikes(), strikes);
}

#[rstest]
#[case::call_at_target(
    &[(40000, 0.95, -0.95), (45000, 0.80, -0.80), (50000, 0.55, -0.55),
      (55000, 0.30, -0.12), (60000, 0.12, -0.10)],
    0.03,
    &["55000"],
)]
#[case::tolerance_band(
    &[(45000, 0.50, -0.50), (50000, 0.32, -0.50), (55000, 0.30, -0.50), (60000, 0.10, -0.10)],
    0.05,
    &["50000", "55000"],
)]
#[case::put_by_magnitude(
    &[(45000, 0.55, -0.30), (50000, 0.55, -0.55), (55000, 0.55, -0.55)],
    0.03,
    &["45000"],
)]
fn test_delta_selects_both_legs_of_matching_strikes(
    #[case] deltas: &[(i64, f64, f64)],
    #[case] tolerance: f64,
    #[case] expected: &[&str],
) {
    let strikes: Vec<_> = deltas.iter().map(|&(strike, _, _)| strike).collect();
    let mut agg = make_delta_aggregator(&strikes, 0.30, tolerance);
    set_atm_via_greeks(&mut agg, 50000.0);
    agg.recompute_active_set();
    assert_eq!(agg.instrument_ids().len(), 2 * strikes.len());

    for &(strike, call, put) in deltas {
        feed_quote_and_greeks(&mut agg, strike, OptionKind::Call, call);
        feed_quote_and_greeks(&mut agg, strike, OptionKind::Put, put);
    }

    let slice = agg.snapshot(1.into());
    let expected: Vec<_> = expected.iter().map(Price::from).collect();
    assert_eq!(slice.calls.keys().copied().collect::<Vec<_>>(), expected);
    assert_eq!(slice.puts.keys().copied().collect::<Vec<_>>(), expected);
}

#[rstest]
#[case::no_greeks(false)]
#[case::no_match(true)]
fn test_delta_falls_back_to_atm_window(#[case] with_greeks: bool) {
    let strikes: Vec<i64> = (40000..=52000).step_by(1000).collect();
    let mut agg = make_delta_aggregator(&strikes, 0.25, 0.05);
    set_atm_via_greeks(&mut agg, 46000.0);
    agg.recompute_active_set();

    for &strike in &strikes {
        if with_greeks {
            feed_quote_and_greeks(&mut agg, strike, OptionKind::Call, 0.50);
            feed_quote_and_greeks(&mut agg, strike, OptionKind::Put, -0.50);
        } else {
            let id = option_id(strike, OptionKind::Call);
            let quote = make_quote(id, "100.00", "101.00");
            agg.update_quote(&quote);
        }
    }

    let slice = agg.snapshot(1.into());
    let fallback: Vec<_> = (41000..=51000)
        .step_by(1000)
        .map(|strike| Price::from(strike.to_string()))
        .collect();
    assert_eq!(slice.calls.keys().copied().collect::<Vec<_>>(), fallback);
    assert!(
        slice
            .calls
            .values()
            .all(|leg| leg.greeks.is_some() == with_greeks)
    );

    if with_greeks {
        assert_eq!(slice.puts.keys().copied().collect::<Vec<_>>(), fallback);
    } else {
        assert!(slice.puts.is_empty());
    }
}

#[rstest]
fn test_delta_waits_for_fallback_window_greeks_before_narrowing() {
    let mut agg = make_delta_aggregator(&[45000, 50000, 55000], 0.30, 0.03);
    set_atm_via_greeks(&mut agg, 50000.0);
    agg.recompute_active_set();

    feed_quote_and_greeks(&mut agg, 55000, OptionKind::Call, 0.30);
    let call = option_id(50000, OptionKind::Call);
    let quote = make_quote(call, "100.00", "101.00");
    agg.update_quote(&quote);

    let slice = agg.snapshot(1.into());
    assert_eq!(slice.strikes(), ["50000", "55000"].map(Price::from));
    assert_eq!(slice.calls[&Price::from("50000")].greeks, None);
}

#[rstest]
fn test_delta_updates_selection_without_resubscribing() {
    let mut agg = make_delta_aggregator(&[45000, 50000, 55000], 0.30, 0.03);
    set_atm_via_greeks(&mut agg, 50000.0);
    let initial_ids: HashSet<_> = agg.recompute_active_set().into_iter().collect();

    for strike in [45000, 50000, 55000] {
        feed_quote_and_greeks(&mut agg, strike, OptionKind::Call, 0.55);
        feed_quote_and_greeks(&mut agg, strike, OptionKind::Put, -0.55);
    }

    feed_quote_and_greeks(&mut agg, 55000, OptionKind::Call, 0.30);
    assert_eq!(agg.snapshot(1.into()).strikes(), [Price::from("55000")]);

    feed_quote_and_greeks(&mut agg, 55000, OptionKind::Call, 0.45);
    feed_quote_and_greeks(&mut agg, 45000, OptionKind::Put, -0.30);

    assert_eq!(agg.snapshot(1.into()).strikes(), [Price::from("45000")]);
    assert_eq!(agg.active_ids(), &initial_ids);
    assert!(agg.check_rebalance(1.into()).is_none());
}
