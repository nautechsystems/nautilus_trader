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

use nautilus_backtest::{
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    engine::BacktestEngine,
};
use nautilus_common::{
    clients::DataClient,
    component::Component,
    msgbus::{self, TypedHandler},
};
use nautilus_core::UnixNanos;
use nautilus_data::client::DataClientAdapter;
use nautilus_execution::{
    engine::stubs::StubExecutionClient,
    models::fee::{FeeModelAny, MakerTakerFeeModel},
};
use nautilus_model::{
    accounts::{Account, AccountAny},
    data::{Data, FundingRateUpdate, MarkPriceUpdate},
    enums::{AccountType, BookType, OmsType, PositionAdjustmentType},
    events::AccountState,
    identifiers::{AccountId, ClientId, InstrumentId, Venue},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    types::{Currency, Money, Price, Quantity},
};
use rstest::rstest;
use rust_decimal_macros::dec;

use super::*;

#[rstest]
fn test_run_processes_scheduled_funding_settlement(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let mut engine = create_engine_with_fee_model(
        FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.0002), dec!(0.0004))).into(),
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(SnapshotNettingFlip::new(
            instrument_id,
            Quantity::from("1.000"),
        ))
        .unwrap();

    let data = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("1000.00"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(UnixNanos::from(4_000_000_000)),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        )),
        quote(instrument_id, "1000.00", "1001.00", 5_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);

    let [position] = positions.as_slice() else {
        panic!("expected one open position");
    };

    let account = cache.account(&position.account_id).unwrap();

    let AccountAny::Margin(_) = &*account else {
        panic!("expected margin account");
    };

    let balance = account.balance(Some(Currency::USDT())).unwrap();

    let [adjustment] = position.adjustments.as_slice() else {
        panic!("expected one position adjustment");
    };

    assert_eq!(adjustment.adjustment_type, PositionAdjustmentType::Funding);
    assert_eq!(adjustment.pnl_change, Some(Money::from("-1 USDT")));
    assert_eq!(adjustment.ts_event, UnixNanos::from(4_000_000_000));
    assert_eq!(position.realized_pnl, Some(Money::from("-1.4004 USDT")));
    assert_eq!(balance.total, Money::from("999998.5996 USDT"));

    let result = engine.get_result();
    assert_eq!(result.summary["iterations"], result.iterations.to_string());
    assert_eq!(
        result.summary["total_events"],
        result.total_events.to_string()
    );
    assert_eq!(
        result.summary["orders.total"],
        result.total_orders.to_string(),
    );
    assert_eq!(
        result.summary["orders.open"],
        cache
            .orders_open_count(None, None, None, None, None)
            .to_string()
    );
    assert_eq!(
        result.summary["orders.closed"],
        cache
            .orders_closed_count(None, None, None, None, None)
            .to_string()
    );
    assert_eq!(
        result.summary["orders.emulated"],
        cache
            .orders_emulated_count(None, None, None, None, None)
            .to_string()
    );
    assert_eq!(
        result.summary["orders.inflight"],
        cache
            .orders_inflight_count(None, None, None, None, None)
            .to_string()
    );
    assert_eq!(
        result.summary["positions.total"],
        result.total_positions.to_string(),
    );
    assert_eq!(
        result.summary["positions.open"],
        cache
            .positions_open_count(None, None, None, None, None)
            .to_string()
    );
    assert_eq!(
        result.summary["positions.closed"],
        cache
            .positions_closed_count(None, None, None, None, None)
            .to_string()
    );
    let snapshot_positions = cache.position_snapshots(None, None).len();
    assert_eq!(
        result.summary["positions.snapshots"],
        snapshot_positions.to_string()
    );
    assert_eq!(
        result.summary["positions.total_with_snapshots"],
        (result.total_positions + snapshot_positions).to_string()
    );
    assert_eq!(result.summary["venues.total"], "1");
    assert_eq!(
        result.summary["account.BINANCE.id"],
        account.id().to_string()
    );
    assert_eq!(result.summary["account.BINANCE.type"], "MARGIN");
    assert_eq!(result.summary["account.BINANCE.base_currency"], "None");
    assert_eq!(
        result.summary["account.BINANCE.event_count"],
        account.event_count().to_string()
    );
    assert_eq!(
        result.summary["account.BINANCE.balance.USDT.total"],
        balance.total.to_string(),
    );
    assert_eq!(
        result.summary["account.BINANCE.balance.USDT.free"],
        balance.free.to_string(),
    );
    assert_eq!(
        result.summary["account.BINANCE.balance.USDT.locked"],
        balance.locked.to_string(),
    );
}

#[rstest]
fn test_funding_settlement_generates_one_account_state(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(false, true)] shutdown_at_boundary: bool,
) {
    // Same setup as `test_run_processes_scheduled_funding_settlement`, so the balance after the
    // funding payment matches the one asserted there
    let mut engine = create_engine_with_fee_model(
        FeeModelAny::MakerTaker(MakerTakerFeeModel::new(dec!(0.0002), dec!(0.0004))).into(),
    );
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(SnapshotNettingFlip::new(
            instrument_id,
            Quantity::from("1.000"),
        ))
        .unwrap();

    let settlement_ns = UnixNanos::from(4_000_000_000);
    let mut data = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("1000.00"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(settlement_ns),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        )),
    ];

    if shutdown_at_boundary {
        let mut stop = ShutdownOnTick::new(instrument_id, 3);
        stop.core.change_order_id_tag("002").unwrap();
        engine.add_strategy(stop).unwrap();
        data.push(quote(
            instrument_id,
            "1000.00",
            "1001.00",
            settlement_ns.as_u64(),
        ));
    }

    data.push(quote(instrument_id, "1000.00", "1001.00", 5_000_000_000));
    engine.add_data(data, None, true, true).unwrap();
    let published = Rc::new(RefCell::new(Vec::<AccountState>::new()));

    let handler = TypedHandler::from({
        let published = Rc::clone(&published);
        move |state: &AccountState| published.borrow_mut().push(state.clone())
    });

    msgbus::subscribe_account_state("events.account.*".into(), handler, None);
    engine.run(None, None, None, false).unwrap();

    if shutdown_at_boundary {
        assert_eq!(engine.backtest_end(), Some(settlement_ns));
    }

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);

    let [position] = positions.as_slice() else {
        panic!("expected one open position");
    };

    let [adjustment] = position.adjustments.as_slice() else {
        panic!("expected one position adjustment");
    };

    assert_eq!(adjustment.ts_event, settlement_ns);
    assert_eq!(adjustment.pnl_change, Some(Money::from("-1 USDT")));
    assert_eq!(adjustment.adjustment_type, PositionAdjustmentType::Funding);

    let account = cache.account(&position.account_id).unwrap();
    let settlement_states: Vec<_> = account
        .events()
        .into_iter()
        .filter(|state| state.ts_event == settlement_ns)
        .collect();

    // The funding payment changes the balance once and leaves the margins unchanged
    assert_eq!(
        settlement_states.len(),
        1,
        "funding settlement generated {} account states; identical balances and margins: {}",
        settlement_states.len(),
        settlement_states
            .windows(2)
            .all(|pair| pair[0].balances == pair[1].balances && pair[0].margins == pair[1].margins),
    );

    let state = &settlement_states[0];
    let prior_state = account
        .events()
        .into_iter()
        .rfind(|state| state.ts_event < settlement_ns)
        .expect("expected an account state before the funding settlement");

    let [balance] = state.balances.as_slice() else {
        panic!("expected one balance");
    };

    assert_eq!(balance.total, Money::from("999998.5996 USDT"));
    assert_eq!(state.margins, prior_state.margins);

    // Account state subscribers see the settlement's state once
    let published_ids: Vec<_> = published
        .borrow()
        .iter()
        .filter(|published| published.ts_event == settlement_ns)
        .map(|published| published.event_id)
        .collect();
    assert_eq!(published_ids, vec![state.event_id]);
}

#[rstest]
fn test_run_settles_distinct_funding_boundaries() {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(SnapshotNettingFlip::new(
            instrument_id,
            Quantity::from("1.000"),
        ))
        .unwrap();
    let first_boundary = UnixNanos::from(4_000_000_000);
    let second_boundary = UnixNanos::from(4_500_000_000);
    let data = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        quote(instrument_id, "1000.00", "1001.00", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("1000.00"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(first_boundary),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.002".parse().unwrap(),
            Some(480),
            Some(second_boundary),
            UnixNanos::from(3_500_000_000),
            UnixNanos::from(3_500_000_000),
        )),
        quote(instrument_id, "1000.00", "1001.00", 5_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);

    let [position] = positions.as_slice() else {
        panic!("expected one open position");
    };

    let [first, second] = position.adjustments.as_slice() else {
        panic!("expected two position adjustments");
    };

    assert_eq!(first.ts_event, first_boundary);
    assert_eq!(first.pnl_change, Some(Money::from("-1 USDT")));
    assert_eq!(second.ts_event, second_boundary);
    assert_eq!(second.pnl_change, Some(Money::from("-2 USDT")));
}

#[rstest]
fn test_run_retries_funding_after_same_timestamp_mark_price() {
    let (mut engine, instrument_id) = create_inverse_funding_engine();
    let boundary = UnixNanos::from(3_000_000_000);
    let data = vec![
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 1_000_000_000),
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("0.0"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(boundary),
            boundary,
            boundary,
        )),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("10000.0"),
            boundary,
            boundary,
        )),
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 4_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_open(None, Some(&instrument_id), None, None, None);

    let [position] = positions.as_slice() else {
        panic!("expected one open position");
    };

    let [adjustment] = position.adjustments.as_slice() else {
        panic!("expected one position adjustment");
    };

    assert_eq!(adjustment.ts_event, boundary);
    assert_eq!(adjustment.pnl_change, Some(Money::from("-0.01 BTC")));
}

#[rstest]
fn test_run_stops_on_unpriced_funding_boundary() {
    let (mut engine, instrument_id) = create_inverse_funding_engine();
    let (exec_client, data_stop_count) = register_stop_counting_clients(&engine);
    let boundary = UnixNanos::from(3_000_000_000);
    let data = vec![
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 1_000_000_000),
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("0.0"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(boundary),
            boundary,
            boundary,
        )),
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 4_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    let first_error = engine.run(None, None, None, false).unwrap_err();
    let second_error = engine.run(None, None, None, false).unwrap_err();
    let end_error = engine.end().unwrap_err();

    assert!(
        first_error
            .to_string()
            .contains("Funding settlement failed"),
        "unexpected error: {first_error:#}"
    );
    assert_eq!(second_error.to_string(), first_error.to_string());
    assert_eq!(end_error.to_string(), first_error.to_string());
    assert!(engine.kernel().trader.borrow().is_stopped());
    assert_eq!(engine.backtest_end(), Some(boundary));
    assert_eq!(exec_client.stop_count(), 1);
    assert_eq!(data_stop_count.get(), 1);
}

#[rstest]
fn test_end_stops_on_unpriced_funding_boundary() {
    let (mut engine, instrument_id) = create_inverse_funding_engine();
    let (exec_client, data_stop_count) = register_stop_counting_clients(&engine);
    let boundary = UnixNanos::from(4_000_000_000);
    let data = vec![
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 1_000_000_000),
        quote_with_size(instrument_id, "10000.0", "10001.0", "100000", 2_000_000_000),
        Data::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("0.0"),
            UnixNanos::from(2_500_000_000),
            UnixNanos::from(2_500_000_000),
        )),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(boundary),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        )),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine
        .run(None, Some(UnixNanos::from(5_000_000_000)), None, true)
        .unwrap();
    assert_eq!(exec_client.stop_count(), 0);
    assert_eq!(data_stop_count.get(), 0);

    let end_error = engine.end().unwrap_err();
    assert_eq!(exec_client.stop_count(), 1);
    assert_eq!(data_stop_count.get(), 1);

    let error = engine.run(None, None, None, false).unwrap_err();

    assert!(
        end_error.to_string().contains("Funding settlement failed"),
        "unexpected error: {end_error:#}"
    );
    assert!(
        error.to_string().contains("Funding settlement failed"),
        "unexpected error: {error:#}"
    );
    assert!(engine.kernel().trader.borrow().is_stopped());
    assert_eq!(engine.backtest_end(), Some(boundary));

    let retry_error = engine.end().unwrap_err();
    assert_eq!(retry_error.to_string(), end_error.to_string());
    assert_eq!(exec_client.stop_count(), 1);
    assert_eq!(data_stop_count.get(), 1);
}

#[rstest]
fn test_run_rejects_late_funding_boundary() {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let data = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(480),
            Some(UnixNanos::from(2_000_000_000)),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        )),
        quote(instrument_id, "1000.00", "1001.00", 4_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    let error = engine.run(None, None, None, false).unwrap_err();

    assert!(
        error.to_string().contains("Late funding boundary"),
        "unexpected error: {error:#}"
    );
    assert_eq!(engine.backtest_end(), Some(UnixNanos::from(3_000_000_000)));
}

#[rstest]
fn test_run_rejects_late_interval_funding_boundary() {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let boundary = UnixNanos::from(60_000_000_000);
    let replay_ts = UnixNanos::from(61_000_000_000);
    let data = vec![
        quote(instrument_id, "1000.00", "1001.00", 1_000_000_000),
        Data::FundingRate(FundingRateUpdate::new(
            instrument_id,
            "0.001".parse().unwrap(),
            Some(1),
            None,
            boundary,
            replay_ts,
        )),
        quote(instrument_id, "1000.00", "1001.00", 62_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();

    let error = engine.run(None, None, None, false).unwrap_err();

    assert!(
        error.to_string().contains("Late funding boundary"),
        "unexpected error: {error:#}"
    );
    assert_eq!(engine.backtest_end(), Some(replay_ts));
}

#[rstest]
fn test_reset_cancels_funding_timer() {
    let mut engine = create_engine();
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let instrument_id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let data = vec![Data::FundingRate(FundingRateUpdate::new(
        instrument_id,
        "0.001".parse().unwrap(),
        Some(480),
        Some(UnixNanos::from(4_000_000_000)),
        UnixNanos::from(1_000_000_000),
        UnixNanos::from(1_000_000_000),
    ))];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, true).unwrap();
    let timer_name = Ustr::from("FUNDING-SETTLEMENT:BINANCE");
    assert!(engine.kernel().clock.borrow().timer_exists(&timer_name));

    engine.reset().unwrap();

    assert!(!engine.kernel().clock.borrow().timer_exists(&timer_name));
}

fn create_inverse_funding_engine() -> (BacktestEngine, InstrumentId) {
    let instrument =
        InstrumentAny::CryptoPerpetual(nautilus_model::instruments::stubs::btcusd_bybit());
    let instrument_id = instrument.id();
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue = SimulatedVenueConfig::builder()
        .venue(Venue::from("BYBIT"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("100 BTC")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue).unwrap();
    engine.add_instrument(&instrument).unwrap();
    engine
        .add_strategy(SnapshotNettingFlip::new(
            instrument_id,
            Quantity::from("100000"),
        ))
        .unwrap();
    (engine, instrument_id)
}

#[derive(Debug)]
struct StopCountingDataClient {
    client_id: ClientId,
    venue: Venue,
    stop_count: Rc<Cell<usize>>,
}

impl DataClient for StopCountingDataClient {
    fn client_id(&self) -> ClientId {
        self.client_id
    }

    fn venue(&self) -> Option<Venue> {
        Some(self.venue)
    }

    fn start(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.stop_count.set(self.stop_count.get() + 1);
        Ok(())
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn dispose(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn is_connected(&self) -> bool {
        true
    }

    fn is_disconnected(&self) -> bool {
        false
    }
}

fn register_stop_counting_clients(
    engine: &BacktestEngine,
) -> (StubExecutionClient, Rc<Cell<usize>>) {
    let client_id = ClientId::from("STOP-COUNT");
    let venue = Venue::from("STOP-COUNT");

    let exec_client = StubExecutionClient::new(
        client_id,
        AccountId::from("STOP-COUNT-001"),
        venue,
        OmsType::Netting,
        None,
    );

    engine
        .kernel()
        .exec_engine
        .borrow_mut()
        .register_client(Box::new(exec_client.clone()))
        .unwrap();

    let data_stop_count = Rc::new(Cell::new(0));

    let data_client = StopCountingDataClient {
        client_id,
        venue,
        stop_count: Rc::clone(&data_stop_count),
    };

    let adapter =
        DataClientAdapter::new(client_id, Some(venue), false, false, Box::new(data_client));
    engine
        .kernel()
        .data_engine
        .borrow_mut()
        .register_client(adapter, Some(venue));

    (exec_client, data_stop_count)
}
