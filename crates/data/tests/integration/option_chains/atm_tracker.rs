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

use nautilus_data::option_chains::AtmTracker;
use nautilus_model::{data::option_chain::OptionGreeks, enums::OptionKind, types::Price};
use rstest::rstest;

use super::fixtures::option_id;

#[rstest]
#[case::default_precision(None, 50500.0, "50500.00")]
#[case::rounded(None, 50500.128, "50500.13")]
#[case::custom_precision(Some(4), 50500.1234, "50500.1234")]
fn test_atm_tracker_update_from_option_greeks(
    #[case] precision: Option<u8>,
    #[case] forward: f64,
    #[case] expected: &str,
    #[values(false, true)] seeded: bool,
) {
    let mut tracker = AtmTracker::new();
    assert_eq!(tracker.atm_price(), None);

    if let Some(precision) = precision {
        tracker.set_forward_precision(precision);
    }

    if seeded {
        let initial = Price::from("50000.00");
        tracker.set_initial_price(initial);
        assert_eq!(tracker.atm_price(), Some(initial));
    }

    let greeks = OptionGreeks {
        instrument_id: option_id(50000, OptionKind::Call),
        underlying_price: Some(forward),
        ..Default::default()
    };

    let updated = tracker.update_from_option_greeks(&greeks);
    let price = tracker.atm_price().unwrap();
    let expected = Price::from(expected);

    assert!(updated);
    assert_eq!(price, expected);
    assert_eq!(price.precision, expected.precision);
}

#[rstest]
#[case::missing(None, None)]
#[case::invalid(Some(f64::NAN), Some("invalid f64 for 'value', was NaN"))]
fn test_atm_tracker_ignores_unusable_forward_prices(
    #[case] forward: Option<f64>,
    #[case] error: Option<&str>,
    #[values(false, true)] seeded: bool,
) {
    let mut tracker = AtmTracker::new();
    let initial = seeded.then(|| Price::from("50000.00"));
    if let Some(price) = initial {
        tracker.set_initial_price(price);
    }

    let greeks = OptionGreeks {
        instrument_id: option_id(50000, OptionKind::Call),
        underlying_price: forward,
        ..Default::default()
    };

    let result = tracker
        .try_update_from_option_greeks(&greeks)
        .map_err(|e| e.to_string());
    assert_eq!(
        result,
        error.map_or(Ok(false), |message| Err(message.to_string()))
    );
    assert_eq!(tracker.atm_price(), initial);

    assert!(!tracker.update_from_option_greeks(&greeks));
    assert_eq!(tracker.atm_price(), initial);
}
