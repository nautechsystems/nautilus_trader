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

use std::{cell::Cell, rc::Rc};

use jiff::civil::Date;
use nautilus_backtest::modules::{
    AccountAdjustmentOutcome, ExchangeContext, SimulationModule, SimulationModuleHandle,
    SimulationModuleResult,
    fx_rollover::{InterestRateRecord, RolloverInterestCalculator},
};
use nautilus_core::UnixNanos;
use nautilus_model::{data::Data, identifiers::InstrumentId};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::json;

#[derive(Debug)]
struct CountingModule {
    resets: Rc<Cell<u32>>,
}

impl SimulationModule for CountingModule {
    fn pre_process(&self, _data: &Data) -> anyhow::Result<()> {
        Ok(())
    }

    fn process(
        &self,
        _ts_now: UnixNanos,
        _ctx: &ExchangeContext,
    ) -> anyhow::Result<SimulationModuleResult> {
        Ok(SimulationModuleResult::NotReady)
    }

    fn acknowledge(&self, _outcomes: &[AccountAdjustmentOutcome]) -> anyhow::Result<()> {
        Ok(())
    }

    fn log_diagnostics(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn reset(&self) -> anyhow::Result<()> {
        self.resets.set(self.resets.get() + 1);
        Ok(())
    }
}

fn sample_records() -> Vec<InterestRateRecord> {
    vec![
        InterestRateRecord {
            location: "AUS".into(),
            time: "2020-Q1".into(),
            value: dec!(0.75),
        },
        InterestRateRecord {
            location: "USA".into(),
            time: "2020-Q1".into(),
            value: dec!(1.50),
        },
        InterestRateRecord {
            location: "JPN".into(),
            time: "2020-Q1".into(),
            value: dec!(-0.10),
        },
        InterestRateRecord {
            location: "USA".into(),
            time: "2020-01".into(),
            value: dec!(1.55),
        },
    ]
}

#[rstest]
fn test_simulation_module_handle_from_rc_clones_shared_module() {
    let resets = Rc::new(Cell::new(0));

    let module: Rc<dyn SimulationModule> = Rc::new(CountingModule {
        resets: resets.clone(),
    });

    let handle = SimulationModuleHandle::from_rc(module);
    let cloned = handle.clone();

    handle.reset().unwrap();
    cloned.reset().unwrap();

    assert_eq!(resets.get(), 2);
    assert_eq!(
        format!("{handle:?}"),
        "SimulationModuleHandle(\"<dyn SimulationModule>\")"
    );
}

#[rstest]
fn test_interest_rate_record_serializes_to_json() {
    let record = InterestRateRecord {
        location: "AUS".into(),
        time: "2020-Q1".into(),
        value: dec!(0.75),
    };

    let value = serde_json::to_value(&record).unwrap();

    assert_eq!(
        value,
        json!({
            "location": "AUS",
            "time": "2020-Q1",
            "value": "0.75",
        })
    );
}

#[rstest]
fn test_calculator_quarterly_lookup() {
    let calc = RolloverInterestCalculator::new(sample_records());
    let date = Date::new(2020, 2, 15).unwrap();
    let instrument_id = InstrumentId::from("AUDUSD.SIM");

    let rate = calc.calc_overnight_rate(instrument_id, date).unwrap();

    // (0.75 - 1.50) / 365 / 100 = -0.00002054...
    let expected = (dec!(0.75) - dec!(1.50)) / dec!(36500);
    assert_eq!(rate, expected);
}

#[rstest]
fn test_calculator_monthly_preferred_over_quarterly() {
    let calc = RolloverInterestCalculator::new(sample_records());
    let date = Date::new(2020, 1, 15).unwrap();
    let instrument_id = InstrumentId::from("USDJPY.SIM");

    let rate = calc.calc_overnight_rate(instrument_id, date).unwrap();

    // Monthly USD rate (1.55) preferred over quarterly (1.50)
    let expected = (dec!(1.55) - (dec!(-0.10))) / dec!(36500);
    assert_eq!(rate, expected);
}

#[rstest]
fn test_calculator_missing_currency() {
    let calc = RolloverInterestCalculator::new(sample_records());
    let date = Date::new(2020, 1, 15).unwrap();
    let instrument_id = InstrumentId::from("EURGBP.SIM");

    let result = calc.calc_overnight_rate(instrument_id, date);
    assert!(result.is_err());
}

#[rstest]
#[case("CAN", "CADUSD.SIM")]
#[case("ZAF", "ZARUSD.SIM")]
fn test_calculator_maps_oecd_location_code(#[case] location: &str, #[case] symbol: &str) {
    let records = vec![
        InterestRateRecord {
            location: location.to_string(),
            time: "2020-Q1".to_string(),
            value: dec!(2.0),
        },
        InterestRateRecord {
            location: "USA".to_string(),
            time: "2020-Q1".to_string(),
            value: dec!(1.5),
        },
    ];
    let calc = RolloverInterestCalculator::new(records);
    let date = Date::new(2020, 2, 15).unwrap();

    let rate = calc
        .calc_overnight_rate(InstrumentId::from(symbol), date)
        .unwrap();
    let expected = (dec!(2.0) - dec!(1.5)) / dec!(36500);

    assert_eq!(rate, expected);
}

#[rstest]
fn test_calculator_rejects_rate_difference_overflow() {
    let records = vec![
        InterestRateRecord {
            location: "AUS".to_string(),
            time: "2020-Q1".to_string(),
            value: Decimal::MAX,
        },
        InterestRateRecord {
            location: "USA".to_string(),
            time: "2020-Q1".to_string(),
            value: Decimal::MIN,
        },
    ];
    let calculator = RolloverInterestCalculator::new(records);
    let error = calculator
        .calc_overnight_rate(
            InstrumentId::from("AUDUSD.SIM"),
            Date::new(2020, 1, 15).unwrap(),
        )
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "overnight interest rate calculation overflow"
    );
}
