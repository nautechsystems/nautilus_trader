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

//! Tests module for `Cache`.

use std::{borrow::Cow, cell::RefCell, process::Command, rc::Rc, sync::Arc};

use ahash::{AHashMap, AHashSet, RandomState};
use bytes::Bytes;
use indexmap::IndexMap;
use nautilus_core::{UUID4, UnixNanos};
#[cfg(feature = "defi")]
use nautilus_model::defi::WEI_PRECISION;
#[cfg(feature = "defi")]
use nautilus_model::defi::{
    AmmType, Blockchain, Chain, Dex, DexType, Pool, PoolIdentifier, PoolProfiler, Token,
    chain::chains, currency::TokenCurrency,
};
use nautilus_model::{
    accounts::AccountAny,
    data::{
        Bar, BarSpecification, BarType, CustomData, DataType, FundingRateUpdate, IndexPriceUpdate,
        InstrumentClose, InstrumentStatus, MarkPriceUpdate, NautilusDataType, QuoteTick, TradeTick,
        greeks::{GreeksData, OptionGreekValues, YieldCurve},
        option_chain::OptionGreeks,
        stubs::stub_custom_data,
    },
    enums::{
        AccountType, AggregationSource, AggressorSide, AssetClass, BarAggregation, BookType,
        ContingencyType, CurrencyType, GreeksConvention, InstrumentClass, InstrumentCloseType,
        LiquiditySide, MarketStatusAction, OmsType, OptionKind, OrderSide, OrderStatus, OrderType,
        PositionAdjustmentType, PositionSide, PriceType, TimeInForce, TriggerType,
    },
    events::{
        AccountState, OrderAccepted, OrderCancelRejected, OrderCanceled, OrderEmulated,
        OrderEventAny, OrderFillVoided, OrderFilled, OrderModifyRejected, OrderPendingCancel,
        OrderPendingUpdate, OrderRejected, OrderReleased, OrderSnapshot, OrderSubmitted,
        OrderUpdated, PositionAdjusted,
        order::spec::{
            OrderCanceledSpec, OrderEmulatedSpec, OrderFillVoidedSpec, OrderFilledSpec,
            OrderReleasedSpec, OrderUpdatedSpec,
        },
        position::snapshot::PositionSnapshot,
    },
    identifiers::{
        AccountId, ActorId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId,
        PositionId, StrategyId, Symbol, TradeId, TraderId, Venue, VenueOrderId,
    },
    instruments::{
        CryptoOption, CryptoPerpetual, CurrencyPair, Instrument, InstrumentAny, OptionContract,
        SyntheticInstrument, stubs::*,
    },
    orderbook::{OrderBook, own::OwnOrderBook},
    orders::{
        Order, OrderAny, OrderError, OrderList,
        builder::OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs, TestOrderStubs, TestOrdersGenerator},
    },
    position::{Position, PositionReplayEvent},
    stubs::TestDefault,
    types::{
        AccountBalance, Currency, MarginBalance, Money, Price, Quantity,
        fixed::{FIXED_PRECISION, MAX_FLOAT_PRECISION},
        money::{MONEY_RAW_MAX, MoneyRaw},
        price::PriceRaw,
    },
};
use parking_lot::Mutex;
use rstest::{fixture, rstest};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::json;
use ustr::Ustr;

use super::handle_persistence_result;
#[cfg(feature = "defi")]
use crate::defi::cache::IntegrityError;
use crate::{
    cache::{
        ACCOUNT_NOT_FOUND, AccountLookupError, CURRENCY_NOT_FOUND, Cache, CacheApi, CacheConfig,
        CacheSnapshotRef, CacheView, CurrencyLookupError, INSTRUMENT_NOT_FOUND,
        InstrumentLookupError, ORDER_BOOK_NOT_FOUND, ORDER_LIST_NOT_FOUND, ORDER_NOT_FOUND,
        OWN_ORDER_BOOK_NOT_FOUND, OrderBookLookupError, OrderListLookupError, OrderLookupError,
        OrderRef, OwnOrderBookLookupError, POSITION_NOT_FOUND, PositionLookupError,
        SYNTHETIC_INSTRUMENT_NOT_FOUND, SyntheticInstrumentLookupError, VenueOrderIdOwnershipError,
        database::{CacheDatabaseAdapter, CacheMap},
    },
    component::ComponentAccessError,
    logging::{
        arm_shutdown_on_error, disarm_shutdown_on_error, init_logging, logger::LoggerConfig,
        take_shutdown_on_error_trigger, writer::FileWriterConfig,
    },
    msgbus::switchboard::MessagingSwitchboard,
    signal::Signal,
};

fn build_order_canceled(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: Option<VenueOrderId>,
    account_id: Option<AccountId>,
) -> OrderCanceled {
    OrderCanceledSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .maybe_venue_order_id(venue_order_id)
        .maybe_account_id(account_id)
        .build()
}

#[expect(clippy::too_many_arguments)]
fn build_order_filled(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    account_id: AccountId,
    trade_id: TradeId,
    order_side: OrderSide,
    order_type: OrderType,
    last_qty: Quantity,
    last_px: Price,
    currency: Currency,
    liquidity_side: LiquiditySide,
    position_id: Option<PositionId>,
    commission: Option<Money>,
) -> OrderFilled {
    OrderFilledSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .venue_order_id(venue_order_id)
        .account_id(account_id)
        .trade_id(trade_id)
        .order_side(order_side)
        .order_type(order_type)
        .last_qty(last_qty)
        .last_px(last_px)
        .currency(currency)
        .liquidity_side(liquidity_side)
        .maybe_position_id(position_id)
        .maybe_commission(commission)
        .build()
}

#[expect(clippy::too_many_arguments)]
fn build_order_updated(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    quantity: Quantity,
    venue_order_id: Option<VenueOrderId>,
    account_id: Option<AccountId>,
    price: Option<Price>,
    trigger_price: Option<Price>,
    protection_price: Option<Price>,
) -> OrderUpdated {
    OrderUpdatedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .quantity(quantity)
        .maybe_venue_order_id(venue_order_id)
        .maybe_account_id(account_id)
        .maybe_price(price)
        .maybe_trigger_price(trigger_price)
        .maybe_protection_price(protection_price)
        .build()
}

fn build_order_released(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    released_price: Price,
) -> OrderReleased {
    OrderReleasedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .released_price(released_price)
        .build()
}

fn build_order_emulated(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
) -> OrderEmulated {
    OrderEmulatedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .build()
}

#[fixture]
fn cache() -> Cache {
    Cache::default()
}

fn assert_orders_eq(actual: &[OrderRef<'_>], expected: &[&OrderAny]) {
    assert_eq!(actual.len(), expected.len(), "order list length mismatch");

    for (a, e) in actual.iter().zip(expected.iter().copied()) {
        assert_eq!(a, e);
    }
}

fn orders_contains(actual: &[OrderRef<'_>], expected: &OrderAny) -> bool {
    actual.iter().any(|r| r == expected)
}

/// Adds a filled, and therefore closed, order to the `cache` and returns it.
fn closed_order_in_cache(
    cache: &mut Cache,
    instrument: &InstrumentAny,
    client_order_id: &str,
) -> OrderAny {
    let account_id = AccountId::new("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new(client_order_id))
        .build();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    update_order_with_event(cache, &mut order, submitted);
    let accepted = TestOrderEventStubs::accepted(
        &order,
        account_id,
        VenueOrderId::new(format!("V-{client_order_id}")),
    );
    update_order_with_event(cache, &mut order, accepted);
    let filled = TestOrderEventStubs::filled(
        &order,
        instrument,
        Some(TradeId::new("T-CLOSED-1")),
        None,
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(cache, &mut order, filled);

    assert!(order.is_closed());
    order
}

/// Adds an opened-then-flattened, and therefore closed, position to the `cache`.
fn closed_position_in_cache(
    cache: &mut Cache,
    instrument: &InstrumentAny,
    position_id: &str,
) -> PositionId {
    let position_id = PositionId::new(position_id);
    let open_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let open_fill = TestOrderEventStubs::filled(
        &open_order,
        instrument,
        Some(TradeId::new("T-OPEN-1")),
        Some(position_id),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        Some(UnixNanos::from(1_000_000_000)),
        None,
    );
    let mut position = Position::new(instrument, open_fill.into());
    cache.add_position(&position, OmsType::Netting).unwrap();

    let close_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();
    let close_fill = TestOrderEventStubs::filled(
        &close_order,
        instrument,
        Some(TradeId::new("T-CLOSE-1")),
        Some(position_id),
        Some(Price::from("1.00010")),
        None,
        None,
        None,
        Some(UnixNanos::from(2_000_000_000)),
        None,
    );
    position.apply(&close_fill.into());
    cache.update_position(&position).unwrap();

    assert!(position.is_closed());
    position_id
}

#[rstest]
fn test_cache_view_borrows_same_cache(audusd_sim: CurrencyPair) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    let view = CacheView::from(cache);
    let borrowed = view.borrow();

    assert!(borrowed.instrument(&audusd_sim.id).is_some());
}

#[rstest]
#[should_panic]
fn test_cache_view_borrow_panics_when_mutably_borrowed() {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let view = CacheView::from(cache.clone());
    let _mutable_borrow = cache.borrow_mut();

    let _borrowed = view.borrow();
}

#[rstest]
fn test_set_external_order_claims_replaces_only_strategy_claims(mut cache: Cache) {
    let strategy_id = StrategyId::from("CLAIMS-001");
    let other_strategy_id = StrategyId::from("CLAIMS-002");
    let audusd = InstrumentId::from("AUD/USD.SIM");
    let gbpusd = InstrumentId::from("GBP/USD.SIM");
    let usdjpy = InstrumentId::from("USD/JPY.SIM");

    cache
        .set_external_order_claims(strategy_id, &[audusd, gbpusd])
        .unwrap();
    cache
        .set_external_order_claims(other_strategy_id, &[usdjpy])
        .unwrap();
    cache
        .set_external_order_claims(strategy_id, &[gbpusd])
        .unwrap();

    assert_eq!(cache.external_order_claim(&audusd), None);
    assert_eq!(cache.external_order_claim(&gbpusd), Some(strategy_id));
    assert_eq!(cache.external_order_claim(&usdjpy), Some(other_strategy_id));
    assert_eq!(
        cache.external_order_claim_instrument_ids(None),
        AHashSet::from([gbpusd, usdjpy])
    );
    assert_eq!(
        cache.external_order_claim_instrument_ids(Some(strategy_id)),
        AHashSet::from([gbpusd])
    );
}

#[rstest]
fn test_set_external_order_claims_conflict_changes_nothing(mut cache: Cache) {
    let strategy_id = StrategyId::from("CLAIMS-001");
    let other_strategy_id = StrategyId::from("CLAIMS-002");
    let audusd = InstrumentId::from("AUD/USD.SIM");
    let gbpusd = InstrumentId::from("GBP/USD.SIM");
    let usdjpy = InstrumentId::from("USD/JPY.SIM");

    cache
        .set_external_order_claims(strategy_id, &[audusd])
        .unwrap();
    cache
        .set_external_order_claims(other_strategy_id, &[gbpusd])
        .unwrap();

    let error = cache
        .set_external_order_claims(other_strategy_id, &[usdjpy, audusd])
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "External order claim for AUD/USD.SIM already exists for CLAIMS-001"
    );
    assert_eq!(cache.external_order_claim(&audusd), Some(strategy_id));
    assert_eq!(cache.external_order_claim(&gbpusd), Some(other_strategy_id));
    assert_eq!(cache.external_order_claim(&usdjpy), None);
}

#[rstest]
fn test_set_external_order_claims_repeated_instrument_changes_nothing(mut cache: Cache) {
    let strategy_id = StrategyId::from("CLAIMS-001");
    let audusd = InstrumentId::from("AUD/USD.SIM");
    let gbpusd = InstrumentId::from("GBP/USD.SIM");
    cache
        .set_external_order_claims(strategy_id, &[audusd])
        .unwrap();

    let error = cache
        .set_external_order_claims(strategy_id, &[gbpusd, gbpusd])
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "External order claim for GBP/USD.SIM appears more than once for CLAIMS-001"
    );
    assert_eq!(cache.external_order_claim(&audusd), Some(strategy_id));
    assert_eq!(cache.external_order_claim(&gbpusd), None);
}

#[rstest]
fn test_register_external_order_claims_is_additive_strict_and_atomic(mut cache: Cache) {
    let strategy_id = StrategyId::from("CLAIMS-001");
    let audusd = InstrumentId::from("AUD/USD.SIM");
    let gbpusd = InstrumentId::from("GBP/USD.SIM");
    let usdjpy = InstrumentId::from("USD/JPY.SIM");

    cache
        .register_external_order_claims(strategy_id, &[audusd])
        .unwrap();
    cache
        .register_external_order_claims(strategy_id, &[gbpusd])
        .unwrap();

    let error = cache
        .register_external_order_claims(strategy_id, &[usdjpy, audusd])
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "External order claim for AUD/USD.SIM already exists for CLAIMS-001"
    );
    assert_eq!(cache.external_order_claim(&audusd), Some(strategy_id));
    assert_eq!(cache.external_order_claim(&gbpusd), Some(strategy_id));
    assert_eq!(cache.external_order_claim(&usdjpy), None);
}

#[rstest]
fn test_register_external_order_claims_rejects_a_repeated_instrument(mut cache: Cache) {
    let strategy_id = StrategyId::from("CLAIMS-001");
    let audusd = InstrumentId::from("AUD/USD.SIM");
    let gbpusd = InstrumentId::from("GBP/USD.SIM");

    let error = cache
        .register_external_order_claims(strategy_id, &[gbpusd, audusd, audusd])
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "External order claim for AUD/USD.SIM appears more than once for CLAIMS-001"
    );
    assert_eq!(cache.external_order_claim(&audusd), None);
    assert_eq!(cache.external_order_claim(&gbpusd), None);
}

#[rstest]
fn test_reset_preserves_external_order_claims(mut cache: Cache) {
    let strategy_id = StrategyId::from("CLAIMS-001");
    let instrument_id = InstrumentId::from("AUDUSD.SIM");
    cache
        .set_external_order_claims(strategy_id, &[instrument_id])
        .unwrap();

    cache.reset();

    assert_eq!(
        cache.external_order_claim(&instrument_id),
        Some(strategy_id)
    );
}

#[rstest]
fn test_cache_api_empty_read_surface_returns_empty(cache: Cache) {
    let cell = RefCell::new(cache);
    let api = CacheApi::new(&cell);
    let venue = Venue::from("SIM");
    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let bar_type = BarType::from("AUD/USD.SIM-1-MINUTE-BID-EXTERNAL");
    let client_order_id = ClientOrderId::from("O-MISSING");
    let venue_order_id = VenueOrderId::from("V-MISSING");
    let account_id = AccountId::from("SIM-001");
    let order_list_id = OrderListId::new("OL-MISSING");
    let position_id = PositionId::new("P-MISSING");
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
    let empty_order_ids: Vec<ClientOrderId> = Vec::new();
    let position = snapshot_test_position();

    assert!(
        api.instruments_by_parent(&venue, &Ustr::from("AUD"), InstrumentClass::Spot)
            .is_empty()
    );
    assert!(api.try_synthetic(&instrument_id).is_err());
    assert!(
        api.bar_types(None, None, AggregationSource::External)
            .is_empty()
    );
    assert!(api.try_order_book(&instrument_id).is_err());
    assert!(api.yield_curve("USD").is_none());
    assert!(api.try_own_order_book(&instrument_id).is_err());
    assert!(api.accounts(&account_id).is_empty());
    assert!(api.accounts_all().is_empty());
    assert!(!api.is_order_pending_cancel_local(&client_order_id));
    assert!(api.orders(None, None, None, None, None).is_empty());
    assert!(api.orders_for_ids(&empty_order_ids, &"empty").is_empty());
    assert!(api.orders_closed(None, None, None, None, None).is_empty());
    assert!(api.orders_for_position(&position_id).is_empty());
    assert!(
        api.orders_for_exec_algorithm(&exec_algorithm_id, None, None, None, None, None)
            .is_empty()
    );
    assert!(api.orders_for_exec_spawn(&client_order_id).is_empty());
    assert_eq!(api.exec_spawn_total_quantity(&client_order_id, false), None);
    assert_eq!(
        api.exec_spawn_total_filled_qty(&client_order_id, false),
        None
    );
    assert_eq!(
        api.exec_spawn_total_leaves_qty(&client_order_id, false),
        None
    );
    assert_eq!(api.orders_closed_count(None, None, None, None, None), 0);
    assert_eq!(
        api.orders_active_local_count(None, None, None, None, None),
        0
    );
    assert_eq!(api.orders_emulated_count(None, None, None, None, None), 0);
    assert_eq!(api.orders_total_count(None, None, None, None, None), 0);
    assert!(!api.has_orders_closed(None, None, None, None, None));
    assert!(!api.has_orders(None, None, None, None, None));
    assert!(api.try_order_list(&order_list_id).is_err());
    assert!(!api.order_list_exists(&order_list_id));
    assert!(api.try_position(&position_id).is_err());
    assert!(!api.is_position_closed(&position_id));
    assert!(api.positions(None, None, None, None, None).is_empty());
    assert!(
        api.positions_closed(None, None, None, None, None)
            .is_empty()
    );
    assert_eq!(api.positions_closed_count(None, None, None, None, None), 0);
    assert_eq!(api.positions_total_count(None, None, None, None, None), 0);
    assert!(!api.has_positions_closed(None, None, None, None, None));
    assert!(!api.has_positions(None, None, None, None, None));
    assert_eq!(api.calculate_unrealized_pnl(&position), None);
    assert_eq!(api.oms_type(&position_id), None);
    assert_eq!(api.position_snapshot_bytes(&position_id), None);
    assert_eq!(api.position_snapshot_count(&position_id), 0);
    assert!(api.position_snapshots(Some(&position_id), None).is_empty());
    assert!(api.position_snapshots_from(&position_id, 0).is_empty());
    assert!(api.position_snapshot_ids(&instrument_id).is_empty());
    assert_eq!(api.strategy_id_for_order(&client_order_id), None);
    assert_eq!(api.strategy_id_for_position(&position_id), None);
    assert_eq!(api.get("missing").unwrap(), None);

    assert_eq!(api.client_order_id(&venue_order_id), None);
    assert_eq!(api.quote_at_index(&instrument_id, 0), None);
    assert_eq!(api.trade_at_index(&instrument_id, 0), None);
    assert_eq!(api.bar_at_index(&bar_type, 0), None);
    assert_eq!(api.mark_price_at_index(&instrument_id, 0), None);
    assert_eq!(api.index_price_at_index(&instrument_id, 0), None);
    assert_eq!(api.funding_rate_at_index(&instrument_id, 0), None);
    assert_eq!(api.mark_price_count(&instrument_id), 0);
    assert_eq!(api.index_price_count(&instrument_id), 0);
    assert_eq!(api.funding_rate_count(&instrument_id), 0);
    assert_eq!(api.instrument_status_count(&instrument_id), 0);
    assert!(!api.has_mark_prices(&instrument_id));
    assert!(!api.has_index_prices(&instrument_id));
    assert!(!api.has_funding_rates(&instrument_id));
    assert!(!api.has_instrument_statuses(&instrument_id));
}

#[rstest]
fn test_cache_api_returns_owned_snapshots_for_populated_queries(mut cache: Cache) {
    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let strategy_id = StrategyId::from("S-API");
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
    let spawn_id = ClientOrderId::from("O-SPAWN");
    let client_order_id = ClientOrderId::from("O-API-1");
    let mut builder = OrderTestBuilder::new(OrderType::Limit);
    builder
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from("2"))
        .client_order_id(client_order_id)
        .strategy_id(strategy_id)
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(spawn_id);
    let order = builder.build();

    let order_list = OrderList::new(
        OrderListId::new("OL-API-1"),
        instrument_id,
        strategy_id,
        vec![client_order_id],
        UnixNanos::from(0),
    );

    let position = snapshot_test_position();
    let position_id = position.id;
    let general_value = Bytes::from_static(b"value");

    cache.add("key", general_value.clone()).unwrap();
    cache.add_order(order.clone(), None, None, false).unwrap();
    cache.add_order_list(order_list.clone()).unwrap();
    cache.add_position(&position, OmsType::Netting).unwrap();

    let cell = RefCell::new(cache);
    let api = CacheApi::new(&cell);

    assert_eq!(api.order(&client_order_id), Some(order.clone()));
    assert_eq!(api.try_order(&client_order_id).unwrap(), order);
    assert_eq!(
        api.orders(None, None, None, None, None),
        vec![order.clone()]
    );
    assert_eq!(
        api.orders_for_ids(&[client_order_id], &"api"),
        vec![order.clone()]
    );
    assert_eq!(
        api.orders_active_local(None, None, None, None, None),
        vec![order.clone()]
    );
    assert_eq!(
        api.orders_for_exec_algorithm(&exec_algorithm_id, None, None, None, None, None),
        vec![order.clone()]
    );
    assert_eq!(api.orders_for_exec_spawn(&spawn_id), vec![order]);
    assert_eq!(
        api.exec_spawn_total_quantity(&spawn_id, false),
        Some(Quantity::from("2"))
    );
    assert_eq!(
        api.exec_spawn_total_filled_qty(&spawn_id, false),
        Some(Quantity::from("0"))
    );
    assert_eq!(
        api.exec_spawn_total_leaves_qty(&spawn_id, false),
        Some(Quantity::from("2"))
    );
    assert_eq!(api.orders_total_count(None, None, None, None, None), 1);
    assert_eq!(
        api.orders_active_local_count(None, None, None, None, None),
        1
    );
    assert!(api.has_orders(None, None, None, None, None));
    assert_eq!(
        api.strategy_id_for_order(&client_order_id),
        Some(strategy_id)
    );

    assert_eq!(api.order_list(&order_list.id), Some(order_list.clone()));
    assert_eq!(
        api.try_order_list(&order_list.id).unwrap(),
        order_list.clone()
    );
    assert!(api.order_list_exists(&order_list.id));

    assert_eq!(api.position(&position_id), Some(position.clone()));
    assert_eq!(api.try_position(&position_id).unwrap(), position.clone());
    assert_eq!(
        api.positions(None, None, None, None, None),
        vec![position.clone()]
    );
    assert_eq!(
        api.positions_open(None, None, None, None, None),
        vec![position.clone()]
    );
    assert_eq!(api.positions_total_count(None, None, None, None, None), 1);
    assert!(api.has_positions(None, None, None, None, None));
    assert_eq!(api.oms_type(&position_id), Some(OmsType::Netting));
    assert_eq!(
        api.strategy_id_for_position(&position_id),
        Some(position.strategy_id)
    );
    assert_eq!(api.get("key").unwrap(), Some(general_value));
}

#[rstest]
#[case::long(OrderSide::Buy, "10.00 USD")]
#[case::short(OrderSide::Sell, "-20.00 USD")]
fn test_calculate_unrealized_pnl_uses_exit_side(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] order_side: OrderSide,
    #[case] expected_pnl: &str,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(order_side)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-PNL")),
        Some(PositionId::new("P-PNL")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from("1.00010"),
        Price::from("1.00020"),
        Quantity::from(100_000),
        Quantity::from(100_000),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_quote(quote).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from(expected_pnl))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_for_flat_position_returns_zero(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-PNL-FLAT")),
        Some(PositionId::new("P-PNL-FLAT")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let mut position = Position::new(&instrument, fill.into());
    position.side = PositionSide::Flat;

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from("1.00010"),
        Price::from("1.00020"),
        Quantity::from(100_000),
        Quantity::from(100_000),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_quote(quote).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::zero(position.settlement_currency))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_for_flat_position_without_quotes_returns_zero(
    cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-PNL-FLAT-NOQ")),
        Some(PositionId::new("P-PNL-FLAT-NOQ")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let mut position = Position::new(&instrument, fill.into());
    position.side = PositionSide::Flat;

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::zero(position.settlement_currency))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_falls_back_to_mark_price(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-PNL-MARK")),
        Some(PositionId::new("P-PNL-MARK")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    let mark_price = MarkPriceUpdate::new(
        instrument.id(),
        Price::from("1.00050"),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_mark_price(mark_price).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("50.00 USD"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_falls_back_to_trade(mut cache: Cache, audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-PNL-TRADE")),
        Some(PositionId::new("P-PNL-TRADE")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    let trade = TradeTick::new(
        instrument.id(),
        Price::from("1.00030"),
        Quantity::from(100_000),
        AggressorSide::Buy,
        TradeId::new("TR-1"),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_trade(trade).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("30.00 USD"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_falls_back_to_bar(mut cache: Cache, audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-PNL-BAR")),
        Some(PositionId::new("P-PNL-BAR")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    let bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::Internal,
    );

    let bar = Bar::new(
        bar_type,
        Price::from("1.00000"),
        Price::from("1.00040"),
        Price::from("0.99990"),
        Price::from("1.00025"),
        Quantity::from(100_000),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_bar(bar).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("25.00 USD"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_source_precedence(mut cache: Cache, audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-PREC")),
        Some(PositionId::new("P-PREC")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    let bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::Internal,
    );

    let bar = Bar::new(
        bar_type,
        Price::from("1.00000"),
        Price::from("1.00040"),
        Price::from("0.99990"),
        Price::from("1.00025"),
        Quantity::from(100_000),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_bar(bar).unwrap();

    // With only bar: 25.00 USD
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("25.00 USD"))
    );

    let trade = TradeTick::new(
        instrument.id(),
        Price::from("1.00030"),
        Quantity::from(100_000),
        AggressorSide::Buy,
        TradeId::new("TR-PREC"),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_trade(trade).unwrap();

    // Trade takes precedence over bar: 30.00 USD
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("30.00 USD"))
    );

    let mark = MarkPriceUpdate::new(
        instrument.id(),
        Price::from("1.00050"),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_mark_price(mark).unwrap();

    // Mark takes precedence over trade and bar: 50.00 USD
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("50.00 USD"))
    );

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from("1.00010"),
        Price::from("1.00020"),
        Quantity::from(100_000),
        Quantity::from(100_000),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_quote(quote).unwrap();

    // Quote takes precedence over all other sources: 10.00 USD
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("10.00 USD"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_skips_sentinel_prices(mut cache: Cache, audusd_sim: CurrencyPair) {
    use nautilus_model::types::price::{ERROR_PRICE, PRICE_ERROR, PRICE_UNDEF};

    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-SENT")),
        Some(PositionId::new("P-SENT")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    let bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::Internal,
    );

    let valid_bar = Bar::new(
        bar_type,
        Price::from("1.00000"),
        Price::from("1.00040"),
        Price::from("0.99990"),
        Price::from("1.00025"),
        Quantity::from(100_000),
        UnixNanos::from(10),
        UnixNanos::from(20),
    );

    cache.add_bar(valid_bar).unwrap();

    let undef_bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Second, PriceType::Last),
        AggregationSource::Internal,
    );

    let undef_bar = Bar::new(
        undef_bar_type,
        Price::from_raw(PRICE_UNDEF, 0),
        Price::from_raw(PRICE_UNDEF, 0),
        Price::from_raw(PRICE_UNDEF, 0),
        Price::from_raw(PRICE_UNDEF, 0),
        Quantity::from(100_000),
        UnixNanos::from(30),
        UnixNanos::from(40),
    );

    cache.add_bar(undef_bar).unwrap();

    // Undefined bar is skipped; falls back to the earlier valid bar
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("25.00 USD"))
    );

    // Trade with PRICE_ERROR is skipped; still falls back to valid bar
    let error_trade = TradeTick::new(
        instrument.id(),
        Price::from_raw(PRICE_ERROR, 0),
        Quantity::from(100_000),
        AggressorSide::Buy,
        TradeId::new("TR-ERR"),
        UnixNanos::from(50),
        UnixNanos::from(60),
    );

    cache.add_trade(error_trade).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("25.00 USD"))
    );

    // Mark price with PRICE_UNDEF is skipped; still falls back to valid bar
    let undef_mark = MarkPriceUpdate::new(
        instrument.id(),
        Price::from_raw(PRICE_UNDEF, 0),
        UnixNanos::from(70),
        UnixNanos::from(80),
    );

    cache.add_mark_price(undef_mark).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("25.00 USD"))
    );

    // Quote with PRICE_UNDEF is skipped; still falls back to valid bar
    let undef_quote = QuoteTick::new(
        instrument.id(),
        Price::from_raw(PRICE_UNDEF, 0),
        Price::from_raw(PRICE_UNDEF, 0),
        Quantity::from(100_000),
        Quantity::from(100_000),
        UnixNanos::from(90),
        UnixNanos::from(100),
    );

    cache.add_quote(undef_quote).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("25.00 USD"))
    );

    // Quote with ERROR_PRICE is skipped without panic; still falls back to valid bar
    let error_price_quote = QuoteTick::new(
        instrument.id(),
        ERROR_PRICE,
        ERROR_PRICE,
        Quantity::from(100_000),
        Quantity::from(100_000),
        UnixNanos::from(110),
        UnixNanos::from(120),
    );

    cache.add_quote(error_price_quote).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("25.00 USD"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_bar_selection_by_ts_init(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-TSINIT")),
        Some(PositionId::new("P-TSINIT")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    let index_bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Index),
        AggregationSource::External,
    );

    cache
        .add_bar(bar(index_bar_type, 3_660_000_000_000.into(), "1.20000"))
        .unwrap();
    assert_eq!(cache.calculate_unrealized_pnl(&position), None);

    // 1-minute bar stamped at open: ts_event=3480, ts_init=3540, close=1.00010
    let min_bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::Internal,
    );

    let min_bar = Bar::new(
        min_bar_type,
        Price::from("1.00000"),
        Price::from("1.00020"),
        Price::from("0.99980"),
        Price::from("1.00010"),
        Quantity::from(100_000),
        UnixNanos::from(3_480_000_000_000),
        UnixNanos::from(3_540_000_000_000),
    );

    cache.add_bar(min_bar).unwrap();

    // 1-hour bar stamped at open: ts_event=0, ts_init=3600, close=1.00050
    let hour_bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Hour, PriceType::Last),
        AggregationSource::Internal,
    );

    let hour_bar = Bar::new(
        hour_bar_type,
        Price::from("1.00000"),
        Price::from("1.00060"),
        Price::from("0.99950"),
        Price::from("1.00050"),
        Quantity::from(100_000),
        UnixNanos::from(0),
        UnixNanos::from(3_600_000_000_000),
    );

    cache.add_bar(hour_bar).unwrap();

    // Even though min_bar has a larger ts_event (3480s > 0s), hour_bar has a larger ts_init (3600s > 3540s).
    // Selection by ts_init must choose the 1-hour bar.
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("50.00 USD"))
    );
}

#[rstest]
#[case(OrderSide::Buy, PositionSide::Long, "10.00 USD")]
#[case(OrderSide::Sell, PositionSide::Short, "-50.00 USD")]
fn test_calculate_unrealized_pnl_bar_selection_equal_close_tie_break(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] side: OrderSide,
    #[case] position_side: PositionSide,
    #[case] expected_pnl: &str,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(side)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-TIE")),
        Some(PositionId::new("P-TIE")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let mut position = Position::new(&instrument, fill.into());
    position.side = position_side;

    let bid_bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Bid),
        AggregationSource::Internal,
    );

    let ask_bar_type = BarType::new(
        instrument.id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Ask),
        AggregationSource::Internal,
    );

    let bid_bar = Bar::new(
        bid_bar_type,
        Price::from("1.00010"),
        Price::from("1.00020"),
        Price::from("1.00000"),
        Price::from("1.00010"),
        Quantity::from(100_000),
        UnixNanos::from(60),
        UnixNanos::from(60),
    );

    let ask_bar = Bar::new(
        ask_bar_type,
        Price::from("1.00050"),
        Price::from("1.00060"),
        Price::from("1.00040"),
        Price::from("1.00050"),
        Quantity::from(100_000),
        UnixNanos::from(60),
        UnixNanos::from(60),
    );

    cache.add_bar(bid_bar).unwrap();
    cache.add_bar(ask_bar).unwrap();

    // For long: Bid bar (1.00010) ranks higher -> PnL = 10 USD
    // For short: Ask bar (1.00050) ranks higher -> PnL = -50 USD
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from(expected_pnl))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_valid_zero_and_negative_quotes_without_cached_instrument(
    mut cache: Cache,
) {
    let esz1 = futures_contract_es(None, None);
    let instrument = InstrumentAny::FuturesContract(esz1);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-FUT-1")),
        Some(PositionId::new("P-FUT-1")),
        Some(Price::from("10.00")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    // Without instrument cached: valid zero quote is accepted
    let zero_quote = QuoteTick::new(
        instrument.id(),
        Price::from("0.00"),
        Price::from("0.01"),
        Quantity::from(10),
        Quantity::from(10),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_quote(zero_quote).unwrap();
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("-10.00 USD"))
    );

    // Without instrument cached: valid negative quote is accepted
    let negative_quote = QuoteTick::new(
        instrument.id(),
        Price::from("-5.00"),
        Price::from("-4.99"),
        Quantity::from(10),
        Quantity::from(10),
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    cache.add_quote(negative_quote).unwrap();
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("-15.00 USD"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_valid_zero_and_negative_quotes_with_cached_instrument(
    mut cache: Cache,
) {
    let esz1 = futures_contract_es(None, None);
    let instrument = InstrumentAny::FuturesContract(esz1);
    cache.add_instrument(instrument.clone()).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-FUT-2")),
        Some(PositionId::new("P-FUT-2")),
        Some(Price::from("10.00")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    // With future instrument cached: valid zero quote is accepted
    let zero_quote = QuoteTick::new(
        instrument.id(),
        Price::from("0.00"),
        Price::from("0.01"),
        Quantity::from(10),
        Quantity::from(10),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_quote(zero_quote).unwrap();
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("-10.00 USD"))
    );

    // With future instrument cached: valid negative quote is accepted
    let negative_quote = QuoteTick::new(
        instrument.id(),
        Price::from("-5.00"),
        Price::from("-4.99"),
        Quantity::from(10),
        Quantity::from(10),
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    cache.add_quote(negative_quote).unwrap();
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("-15.00 USD"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_rejects_negative_quote_when_instrument_forbids_negative_prices(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    cache.add_instrument(instrument.clone()).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-AUDUSD-NEG")),
        Some(PositionId::new("P-AUDUSD-NEG")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    let negative_quote = QuoteTick::new(
        instrument.id(),
        Price::from("-1.00000"),
        Price::from("-0.99990"),
        Quantity::from(100_000),
        Quantity::from(100_000),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_quote(negative_quote).unwrap();
    assert_eq!(cache.calculate_unrealized_pnl(&position), None);
}

#[rstest]
fn test_calculate_unrealized_pnl_skips_zero_mark_for_inverse_position_without_cached_instrument(
    mut cache: Cache,
    btcusd_inverse_perp: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(btcusd_inverse_perp);
    // Deliberately do not add instrument to cache to test fallback without cached instrument
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-INV-1")),
        Some(PositionId::new("P-INV-1")),
        Some(Price::from("50000.0")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());
    assert!(position.is_inverse);

    // Zero mark price must be skipped for inverse position rather than masking the valid trade
    let zero_mark = MarkPriceUpdate::new(
        instrument.id(),
        Price::from("0.0"),
        UnixNanos::from(10),
        UnixNanos::from(20),
    );

    cache.add_mark_price(zero_mark).unwrap();

    let trade = TradeTick::new(
        instrument.id(),
        Price::from("50000.0"),
        Quantity::from(100),
        AggressorSide::Buy,
        TradeId::new("TR-INV-VAL"),
        UnixNanos::from(30),
        UnixNanos::from(40),
    );

    cache.add_trade(trade).unwrap();

    // With entry 50000.0 and trade 50000.0, unrealized PnL is zero BTC
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("0.00000000 BTC"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_skips_empty_quote_side_and_falls_back(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-EMPTY-SIDE")),
        Some(PositionId::new("P-EMPTY-SIDE")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    // Quote with zero price and zero size on the exit side (Bid for Long)
    let empty_bid_quote = QuoteTick::new(
        instrument.id(),
        Price::from("0.00000"),
        Price::from("1.00050"),
        Quantity::from(0),
        Quantity::from(100_000),
        UnixNanos::from(10),
        UnixNanos::from(20),
    );

    cache.add_quote(empty_bid_quote).unwrap();

    // Mark price is valid fallback
    let mark = MarkPriceUpdate::new(
        instrument.id(),
        Price::from("1.00025"),
        UnixNanos::from(30),
        UnixNanos::from(40),
    );

    cache.add_mark_price(mark).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("25.00 USD"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_valid_zero_quote_for_inverse_option_without_cached_instrument(
    mut cache: Cache,
    mut crypto_option_btc_deribit: CryptoOption,
) {
    crypto_option_btc_deribit.is_inverse = true;
    crypto_option_btc_deribit.multiplier = Quantity::from("0.01");
    let instrument = InstrumentAny::CryptoOption(crypto_option_btc_deribit);

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-INV-OPT-1")),
        Some(PositionId::new("P-INV-OPT-1")),
        Some(Price::from("0.020")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());
    assert!(position.is_inverse);

    // Without instrument cached: valid zero bid quote with positive size is accepted for inverse option
    let zero_bid_quote = QuoteTick::new(
        instrument.id(),
        Price::from("0.000"),
        Price::from("0.005"),
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_quote(zero_bid_quote).unwrap();
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("-0.002 BTC"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_valid_zero_quote_for_inverse_option_with_cached_instrument(
    mut cache: Cache,
    mut crypto_option_btc_deribit: CryptoOption,
) {
    crypto_option_btc_deribit.is_inverse = true;
    crypto_option_btc_deribit.multiplier = Quantity::from("0.01");
    let instrument = InstrumentAny::CryptoOption(crypto_option_btc_deribit);
    cache.add_instrument(instrument.clone()).unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-INV-OPT-2")),
        Some(PositionId::new("P-INV-OPT-2")),
        Some(Price::from("0.020")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());
    assert!(position.is_inverse);

    // With inverse option cached: valid zero bid quote with positive size is accepted
    let zero_bid_quote = QuoteTick::new(
        instrument.id(),
        Price::from("0.000"),
        Price::from("0.005"),
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_quote(zero_bid_quote).unwrap();
    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("-0.002 BTC"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_skips_non_positive_mark_for_currency_pair(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[values(false, true)] cache_instrument: bool,
    #[values("0.00000", "-1.00000")] mark_str: &str,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    if cache_instrument {
        cache.add_instrument(instrument.clone()).unwrap();
    }

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-AUDUSD-MARK")),
        Some(PositionId::new("P-AUDUSD-MARK")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    let invalid_mark = MarkPriceUpdate::new(
        instrument.id(),
        Price::from(mark_str),
        UnixNanos::from(10),
        UnixNanos::from(20),
    );

    cache.add_mark_price(invalid_mark).unwrap();

    let trade = TradeTick::new(
        instrument.id(),
        Price::from("1.00030"),
        Quantity::from(100_000),
        AggressorSide::Buy,
        TradeId::new("TR-AUDUSD-VAL"),
        UnixNanos::from(30),
        UnixNanos::from(40),
    );

    cache.add_trade(trade).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("30.00 USD"))
    );
}

#[rstest]
fn test_calculate_unrealized_pnl_skips_non_positive_quote_without_cached_instrument(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[values("0.00000", "-1.00000")] bid_str: &str,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-AUDUSD-QUOTE")),
        Some(PositionId::new("P-AUDUSD-QUOTE")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    let invalid_quote = QuoteTick::new(
        instrument.id(),
        Price::from(bid_str),
        Price::from("1.00050"),
        Quantity::from(100_000),
        Quantity::from(100_000),
        UnixNanos::from(10),
        UnixNanos::from(20),
    );

    cache.add_quote(invalid_quote).unwrap();

    let trade = TradeTick::new(
        instrument.id(),
        Price::from("1.00030"),
        Quantity::from(100_000),
        AggressorSide::Buy,
        TradeId::new("TR-AUDUSD-Q-VAL"),
        UnixNanos::from(30),
        UnixNanos::from(40),
    );

    cache.add_trade(trade).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from("30.00 USD"))
    );
}

#[rstest]
#[case::commodity_zero(InstrumentAny::Commodity(commodity_gold()), "0.00", "-10.00 USD")]
#[case::commodity_negative(InstrumentAny::Commodity(commodity_gold()), "-5.00", "-15.00 USD")]
#[case::equity_zero(InstrumentAny::Equity(equity_aapl()), "0.00", "2.00 USD")]
#[case::equity_negative(InstrumentAny::Equity(equity_aapl()), "-5.00", "2.00 USD")]
fn test_calculate_unrealized_pnl_non_positive_spot_quotes(
    mut cache: Cache,
    #[case] instrument: InstrumentAny,
    #[case] bid: &str,
    #[case] expected_pnl: &str,
    #[values(false, true)] cache_instrument: bool,
) {
    if cache_instrument {
        cache.add_instrument(instrument.clone()).unwrap();
    }

    let fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .position_id(PositionId::new("P-SPOT"))
        .last_qty(Quantity::from(1))
        .last_px(Price::from("10.00"))
        .currency(Currency::USD())
        .build();
    let position = Position::new(&instrument, fill);

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from(bid),
        Price::from("1.00"),
        Quantity::from(10),
        Quantity::from(20),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    let mark = MarkPriceUpdate::new(
        instrument.id(),
        Price::from("12.00"),
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    cache.add_quote(quote).unwrap();
    cache.add_mark_price(mark).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from(expected_pnl))
    );
}

#[rstest]
#[case::empty(0, "2.00 USD")]
#[case::populated(10, "-10.00 USD")]
fn test_calculate_unrealized_pnl_zero_futures_quote_requires_size(
    mut cache: Cache,
    #[case] size: i64,
    #[case] expected_pnl: &str,
) {
    let instrument = InstrumentAny::FuturesContract(futures_contract_es(None, None));
    let fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .position_id(PositionId::new("P-ZERO-SIZE"))
        .last_qty(Quantity::from(1))
        .last_px(Price::from("10.00"))
        .currency(Currency::USD())
        .build();
    let position = Position::new(&instrument, fill);

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from("0.00"),
        Price::from("1.00"),
        Quantity::from(size),
        Quantity::from(20),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    let mark = MarkPriceUpdate::new(
        instrument.id(),
        Price::from("12.00"),
        UnixNanos::from(3),
        UnixNanos::from(4),
    );

    cache.add_quote(quote).unwrap();
    cache.add_mark_price(mark).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from(expected_pnl))
    );
}

#[rstest]
#[case("0.00", "-10.00 USD")]
#[case("-5.00", "-15.00 USD")]
fn test_calculate_unrealized_pnl_legacy_commodity_quote(
    mut cache: Cache,
    #[case] bid: &str,
    #[case] expected_pnl: &str,
) {
    let instrument = InstrumentAny::Commodity(commodity_gold());
    let fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .position_id(PositionId::new("P-LEGACY-COMMODITY"))
        .last_qty(Quantity::from(1))
        .last_px(Price::from("10.00"))
        .currency(Currency::USD())
        .build();
    let position = Position::new(&instrument, fill);
    let mut serialized = serde_json::to_value(position).unwrap();
    serialized
        .as_object_mut()
        .unwrap()
        .remove("allows_negative_price");
    let position: Position = serde_json::from_value(serialized).unwrap();

    let quote = QuoteTick::new(
        instrument.id(),
        Price::from(bid),
        Price::from("1.00"),
        Quantity::from(10),
        Quantity::from(20),
        UnixNanos::from(1),
        UnixNanos::from(2),
    );

    cache.add_quote(quote).unwrap();

    assert_eq!(
        cache.calculate_unrealized_pnl(&position),
        Some(Money::from(expected_pnl))
    );
}

#[rstest]
fn test_build_index_when_empty(mut cache: Cache) {
    cache.build_index();
}

#[rstest]
fn test_build_index_removes_account_replaced_by_reload() {
    let mut cache = Cache::default();
    let account = AccountAny::default();
    let account_id = account.id();
    let venue = account_id.get_issuer();
    cache.add_account(account).unwrap();

    futures::executor::block_on(cache.cache_accounts()).expect("cache accounts");
    cache.build_index();

    assert!(cache.account(&account_id).is_none());
    assert_eq!(cache.account_id(&venue), None);
    assert!(cache.account_for_venue(&venue).is_none());
    assert!(cache.accounts_all_owned().is_empty());
}

#[rstest]
fn test_build_index_removes_order_replaced_by_reload() {
    let mut cache = Cache::default();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .client_order_id(ClientOrderId::from("O-STALE"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    let venue = order.instrument_id().venue;
    let instrument_id = order.instrument_id();
    let strategy_id = order.strategy_id();
    cache
        .add_order(
            order,
            Some(PositionId::from("P-STALE")),
            Some(ClientId::from("CLIENT-STALE")),
            false,
        )
        .unwrap();

    futures::executor::block_on(cache.cache_orders()).expect("cache orders");
    cache.build_index();

    assert!(!cache.order_exists(&client_order_id));
    assert_eq!(cache.position_id(&client_order_id), None);
    assert_eq!(cache.client_id(&client_order_id), None);
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 0);
    assert_eq!(
        cache.orders_total_count(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            None,
            None,
        ),
        0
    );
    assert!(cache.orders(None, None, None, None, None).is_empty());
}

#[rstest]
fn test_build_index_removes_position_replaced_by_reload() {
    let mut cache = Cache::default();
    let position = snapshot_test_position();
    let position_id = position.id;
    let venue = position.instrument_id.venue;
    let instrument_id = position.instrument_id;
    let strategy_id = position.strategy_id;
    let account_id = position.account_id;
    cache
        .add_position_without_order(&position, OmsType::Hedging)
        .unwrap();

    futures::executor::block_on(cache.cache_positions()).expect("cache positions");
    cache.build_index();

    assert!(!cache.position_exists(&position_id));
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 0);
    assert_eq!(
        cache.positions_total_count(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            Some(&account_id),
            None,
        ),
        0
    );
    assert!(cache.positions(None, None, None, None, None).is_empty());
    assert_eq!(cache.oms_type(&position_id), None);
}

#[rstest]
fn test_build_index_replaces_combined_reload_and_preserves_persisted_mappings(
    audusd_sim: CurrencyPair,
) {
    let account = AccountAny::default();
    let account_id = account.id();
    let account_venue = account_id.get_issuer();
    let instrument_id = audusd_sim.id;
    let venue = instrument_id.venue;
    let strategy_id = StrategyId::from("S-RELOADED");
    let client_order_id = ClientOrderId::from("O-RELOADED");
    let client_id = ClientId::from("CLIENT-RELOADED");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .strategy_id(strategy_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let position = snapshot_test_position();
    let position_id = position.id;
    let position_strategy_id = position.strategy_id;
    let position_account_id = position.account_id;

    let mut database =
        SnapshotBlobTestDatabase::with_position_oms(position.clone(), OmsType::Hedging);
    database.accounts.insert(account_id, account.clone());
    database.orders.insert(client_order_id, order.clone());
    database
        .order_positions
        .insert(client_order_id, position_id);
    database.order_clients.insert(client_order_id, client_id);

    let mut cache = Cache::new(None, Some(Box::new(database)));
    let stale_account_event =
        account_state_with_balances(AccountId::from("SIM-STALE"), &[Currency::USD()]);
    let stale_account =
        AccountAny::from_events(std::slice::from_ref(&stale_account_event)).unwrap();
    let stale_account_id = stale_account.id();
    let stale_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(currency_pair_btcusdt().id)
        .client_order_id(ClientOrderId::from("O-STALE"))
        .strategy_id(StrategyId::from("S-STALE"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1"))
        .build();
    let stale_order_id = stale_order.client_order_id();
    let stale_venue_order_id = VenueOrderId::from("V-STALE");
    let mut stale_position = snapshot_test_position();
    stale_position.id = PositionId::from("P-STALE");
    let stale_position_id = stale_position.id;
    cache.add_account(stale_account).unwrap();
    cache
        .add_order(
            stale_order.clone(),
            Some(stale_position_id),
            Some(ClientId::from("CLIENT-STALE")),
            false,
        )
        .unwrap();
    cache
        .index_venue_order_id(&stale_order_id, &stale_venue_order_id)
        .unwrap();
    cache.update_order_pending_cancel_local(&stale_order);
    cache
        .add_position_without_order(&stale_position, OmsType::Netting)
        .unwrap();

    futures::executor::block_on(cache.cache_all()).expect("cache all");
    cache.build_index();

    let accounts = cache.accounts_all_owned();
    assert_eq!(accounts, vec![account]);
    assert!(cache.account(&stale_account_id).is_none());
    assert_eq!(
        cache.account_for_venue(&account_venue).unwrap().id(),
        account_id
    );

    let orders = cache.orders(None, None, None, None, None);
    assert_orders_eq(&orders, &[&order]);
    drop(orders);
    assert!(cache.order_exists(&client_order_id));
    assert!(!cache.order_exists(&stale_order_id));
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);
    assert_eq!(
        cache.orders_total_count(
            Some(&venue),
            Some(&instrument_id),
            Some(&strategy_id),
            None,
            None,
        ),
        1
    );

    let positions = cache.positions(None, None, None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(*positions[0], position);
    drop(positions);
    assert!(cache.position_exists(&position_id));
    assert!(!cache.position_exists(&stale_position_id));
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
    assert_eq!(
        cache.positions_total_count(
            Some(&position.instrument_id.venue),
            Some(&position.instrument_id),
            Some(&position_strategy_id),
            Some(&position_account_id),
            None,
        ),
        1
    );

    assert_eq!(cache.client_id(&client_order_id), Some(&client_id));
    assert_eq!(cache.position_id(&client_order_id), Some(&position_id));
    assert_eq!(cache.oms_type(&position_id), Some(OmsType::Hedging));
    assert_eq!(cache.client_id(&stale_order_id), None);
    assert_eq!(cache.position_id(&stale_order_id), None);
    assert_eq!(cache.client_order_id(&stale_venue_order_id), None);
    assert_eq!(cache.venue_order_id(&stale_order_id), None);
    assert!(!cache.is_order_pending_cancel_local(&stale_order_id));
    assert_eq!(cache.oms_type(&stale_position_id), None);
    assert!(cache.check_integrity());
}

#[rstest]
fn test_load_rebuilds_order_lists_from_restored_orders(#[values(false, true)] orders_only: bool) {
    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let strategy_id = StrategyId::from("S-001");
    let list_id = OrderListId::from("OL-1");
    let bracket_id = OrderListId::from("OL-2");
    let stale_list_id = OrderListId::from("OL-STALE");

    let build = |id: &str, list_id: Option<OrderListId>, parent: Option<&str>, ts_init: u64| {
        let mut builder = OrderTestBuilder::new(OrderType::Market);
        builder
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from(id))
            .quantity(Quantity::from(1))
            .ts_init(UnixNanos::from(ts_init));

        if let Some(list_id) = list_id {
            builder.order_list_id(list_id);
        }

        if let Some(parent) = parent {
            builder.parent_order_id(ClientOrderId::from(parent));
        }

        let order = builder.build();
        (order.client_order_id(), order)
    };

    let spawned = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-9-E1"))
        .order_list_id(list_id)
        .exec_algorithm_id(ExecAlgorithmId::from("TWAP"))
        .exec_spawn_id(ClientOrderId::from("O-9"))
        .quantity(Quantity::from(1))
        .ts_init(UnixNanos::from(9))
        .build();

    let database = SnapshotBlobTestDatabase {
        orders: AHashMap::from([
            build("O-10", Some(list_id), None, 5),
            build("O-9", Some(list_id), None, 5),
            build("O-11", Some(list_id), None, 4),
            build("O-1", Some(bracket_id), Some("O-3"), 7),
            build("O-2", Some(bracket_id), Some("O-3"), 7),
            build("O-3", Some(bracket_id), None, 8),
            build("O-STANDALONE", None, None, 6),
            (spawned.client_order_id(), spawned),
        ]),
        ..Default::default()
    };

    let mut cache = Cache::new(None, Some(Box::new(database)));

    for order_list_id in [list_id, stale_list_id] {
        let order_list = OrderList::new(
            order_list_id,
            instrument_id,
            strategy_id,
            vec![ClientOrderId::from("O-STALE")],
            UnixNanos::default(),
        );

        cache.add_order_list(order_list).unwrap();
    }

    for _ in 0..2 {
        if orders_only {
            futures::executor::block_on(cache.cache_orders()).unwrap();
        } else {
            futures::executor::block_on(cache.cache_all()).unwrap();
        }

        let mut order_lists = cache.order_lists(None, None, Some(&strategy_id), None);
        order_lists.sort_by_key(|order_list| order_list.id);

        let fields = order_lists
            .into_iter()
            .map(|order_list| {
                let members = order_list
                    .client_order_ids
                    .iter()
                    .map(ClientOrderId::as_str)
                    .collect::<Vec<_>>();

                (
                    order_list.id,
                    order_list.instrument_id,
                    order_list.strategy_id,
                    members,
                    order_list.ts_init.as_u64(),
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(
            fields,
            vec![
                (
                    list_id,
                    instrument_id,
                    strategy_id,
                    vec!["O-11", "O-9", "O-10"],
                    5
                ),
                (
                    bracket_id,
                    instrument_id,
                    strategy_id,
                    vec!["O-3", "O-1", "O-2"],
                    8
                ),
            ]
        );
    }
}

#[rstest]
fn test_build_index_restores_open_orders_for_position_after_load(audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let entry_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::new("O-ENTRY"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let mut entry_order = TestOrderStubs::make_accepted_order(&entry_order);
    let fill = OrderFilledTestBuilder::new(&entry_order, &instrument)
        .without_position_id()
        .build();
    entry_order.apply(fill.clone()).unwrap();

    let OrderEventAny::Filled(mut position_fill) = fill else {
        panic!("Expected the entry order to be filled");
    };

    // Recover the entry from fill history and the stop from the persisted mapping
    let position_id = PositionId::new("P-ENTRY");
    position_fill.position_id = Some(position_id);
    let position = Position::new(&instrument, position_fill);
    let destination = snapshot_test_position();
    let destination_id = destination.id;
    let strategy_id = position.strategy_id;
    let entry_order_id = entry_order.client_order_id();
    let stop_order_id = ClientOrderId::new("O-STOP");
    let mut stop_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(stop_order_id)
        .strategy_id(position.strategy_id)
        .side(OrderSide::Sell)
        .quantity(position.quantity)
        .trigger_price(Price::from("0.99900"))
        .reduce_only(true)
        .build();
    let accepted = TestOrderEventStubs::accepted(
        &stop_order,
        position.account_id,
        VenueOrderId::new("V-STOP"),
    );
    stop_order.apply(accepted).unwrap();

    let database = SnapshotBlobTestDatabase {
        orders: AHashMap::from([(entry_order_id, entry_order), (stop_order_id, stop_order)]),
        positions: AHashMap::from([(position_id, position), (destination_id, destination)]),
        order_positions: AHashMap::from([(stop_order_id, position_id)]),
        ..Default::default()
    };

    let mut cache = Cache::new(None, Some(Box::new(database)));
    futures::executor::block_on(cache.cache_all()).unwrap();
    cache.build_index();

    assert_eq!(cache.position_id(&stop_order_id), Some(&position_id));
    assert_eq!(cache.order_ref(&stop_order_id).unwrap().position_id(), None);
    assert!(cache.is_order_open(&stop_order_id));
    assert_eq!(
        order_id_set(&cache.orders_for_position(&position_id)),
        AHashSet::from([entry_order_id, stop_order_id]),
    );
    assert!(cache.check_integrity());

    let venue = instrument.id().venue;
    cache
        .add_position_id(&position_id, &venue, &entry_order_id, &strategy_id)
        .unwrap();

    for order_id in [entry_order_id, stop_order_id] {
        cache
            .add_position_id(&destination_id, &venue, &order_id, &strategy_id)
            .unwrap();
    }

    assert_eq!(cache.position_id(&stop_order_id), Some(&destination_id));
    assert_eq!(
        order_id_set(&cache.orders_for_position(&destination_id)),
        AHashSet::from([entry_order_id, stop_order_id]),
    );

    let stop_order = cache.order_owned(&stop_order_id).unwrap();
    let canceled = TestOrderEventStubs::canceled(
        &stop_order,
        stop_order.account_id().unwrap(),
        stop_order.venue_order_id(),
    );
    cache.update_order(&canceled).unwrap();
    cache.purge_order(stop_order_id, false).unwrap();

    assert_eq!(
        order_id_set(&cache.orders_for_position(&position_id)),
        AHashSet::from([entry_order_id]),
    );
    assert_eq!(
        order_id_set(&cache.orders_for_position(&destination_id)),
        AHashSet::from([entry_order_id]),
    );
    assert!(cache.check_integrity());
}

#[rstest]
#[case::retained(false)]
#[case::cleared(true)]
fn test_build_index_restores_bidirectional_venue_order_id_lookup(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] clear_index: bool,
) {
    let account_id = AccountId::from("SIM-001");
    let original_venue_order_id = VenueOrderId::from("V-ORIGINAL");
    let updated_venue_order_id = VenueOrderId::from("V-UPDATED");
    let reported_venue_order_id = VenueOrderId::from("V-REPORTED");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    update_order_with_event(&mut cache, &mut order, submitted);

    let accepted = TestOrderEventStubs::accepted(&order, account_id, original_venue_order_id);
    update_order_with_event(&mut cache, &mut order, accepted);

    let client_order_id = order.client_order_id();
    let updated = build_order_updated(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        order.quantity(),
        Some(updated_venue_order_id),
        Some(account_id),
        order.price(),
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Updated(updated));
    cache
        .index_venue_order_id(&client_order_id, &reported_venue_order_id)
        .unwrap();

    if clear_index {
        cache.clear_index();
    }

    cache.build_index();

    assert_eq!(
        cache.client_order_id(&original_venue_order_id),
        Some(&client_order_id)
    );
    assert_eq!(
        cache.client_order_id(&updated_venue_order_id),
        Some(&client_order_id)
    );
    assert_eq!(
        cache.client_order_id(&reported_venue_order_id),
        if clear_index {
            None
        } else {
            Some(&client_order_id)
        }
    );
    assert_eq!(
        cache.venue_order_id(&client_order_id),
        Some(&updated_venue_order_id)
    );
}

#[rstest]
fn test_build_index_restores_pending_cancel_order(mut cache: Cache) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();
    cache.update_order_pending_cancel_local(&order);
    assert!(cache.is_order_pending_cancel_local(&client_order_id));

    cache.build_index();

    assert!(cache.is_order_pending_cancel_local(&client_order_id));
}

#[rstest]
fn test_build_index_preserves_orderless_position_strategy_bucket(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    let strategy_id = order.strategy_id();
    let position_id = PositionId::new("P-ORDERLESS-BUILD-INDEX");
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-ORDERLESS-BUILD-INDEX")),
        Some(position_id),
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());

    cache
        .add_position_without_order(&position, OmsType::Netting)
        .unwrap();
    assert!(!cache.order_exists(&client_order_id));
    assert_eq!(cache.position_id(&client_order_id), None);
    assert!(
        cache
            .index
            .strategy_orders
            .get(&strategy_id)
            .is_some_and(|orders| orders.is_empty())
    );
    assert!(
        cache
            .index
            .position_orders
            .get(&position_id)
            .is_some_and(|orders| orders.is_empty())
    );
    assert!(cache.orders_for_position(&position_id).is_empty());
    assert!(cache.check_integrity());

    cache.clear_index();
    cache.build_index();

    assert!(!cache.order_exists(&client_order_id));
    assert_eq!(cache.position_id(&client_order_id), None);
    assert!(
        cache
            .index
            .strategy_orders
            .get(&strategy_id)
            .is_some_and(|orders| orders.is_empty())
    );
    assert!(
        cache
            .index
            .position_orders
            .get(&position_id)
            .is_some_and(|orders| orders.is_empty())
    );
    assert!(cache.orders_for_position(&position_id).is_empty());
    assert!(cache.check_integrity());
}

#[rstest]
fn test_build_index_restores_state_rich_query_surface(mut cache: Cache, audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let account = AccountAny::default();
    let account_id = account.id();
    let account_venue = account_id.get_issuer();
    let strategy_id = StrategyId::from("S-BUILD-INDEX");
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
    let exec_spawn_id = ClientOrderId::from("O-BUILD-SPAWN");

    cache.add_account(account).unwrap();

    let mut open_order_builder = OrderTestBuilder::new(OrderType::Limit);
    open_order_builder
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-BUILD-OPEN"))
        .strategy_id(strategy_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from("2"))
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(exec_spawn_id);
    let mut open_order = open_order_builder.build();
    cache
        .add_order(open_order.clone(), None, None, false)
        .unwrap();
    promote_to_open(
        &mut cache,
        &mut open_order,
        account_id,
        VenueOrderId::from("V-BUILD-OPEN"),
    );

    let closed_order = closed_order_in_cache(&mut cache, &instrument, "O-BUILD-CLOSED");

    let mut inflight_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-BUILD-INFLIGHT"))
        .strategy_id(strategy_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("3"))
        .build();
    cache
        .add_order(inflight_order.clone(), None, None, false)
        .unwrap();
    let submitted = TestOrderEventStubs::submitted(&inflight_order, account_id);
    update_order_with_event(&mut cache, &mut inflight_order, submitted);

    let emulated_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-BUILD-EMULATED"))
        .strategy_id(strategy_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("4"))
        .trigger_price(Price::from("1.00010"))
        .emulation_trigger(TriggerType::LastPrice)
        .build();
    cache
        .add_order(emulated_order.clone(), None, None, false)
        .unwrap();

    let open_position = snapshot_test_position();
    let open_position_id = open_position.id;
    cache
        .add_position_without_order(&open_position, OmsType::Hedging)
        .unwrap();
    let mut closed_position = snapshot_test_position();
    closed_position.id = PositionId::new("P-BUILD-CLOSED");
    closed_position.side = PositionSide::Flat;
    closed_position.ts_closed = Some(UnixNanos::from(1));
    let closed_position_id = closed_position.id;
    cache
        .add_position_without_order(&closed_position, OmsType::Netting)
        .unwrap();
    cache.update_position(&closed_position).unwrap();

    assert!(open_order.is_open());
    assert!(closed_order.is_closed());
    assert!(inflight_order.is_inflight());
    assert!(cache.is_order_emulated(&emulated_order.client_order_id()));
    assert!(open_position.is_open());
    assert!(closed_position.is_closed());
    assert!(cache.check_integrity());

    let order_ids = cache
        .client_order_ids(None, None, None, None)
        .into_iter()
        .collect::<AHashSet<_>>();
    let open_order_ids = order_id_set(&cache.orders_open(None, None, None, None, None));
    let closed_order_ids = order_id_set(&cache.orders_closed(None, None, None, None, None));
    let active_order_ids = order_id_set(&cache.orders_active_local(None, None, None, None, None));
    let emulated_order_ids = order_id_set(&cache.orders_emulated(None, None, None, None, None));
    let inflight_order_ids = order_id_set(&cache.orders_inflight(None, None, None, None, None));
    let exec_algorithm_order_ids = order_id_set(&cache.orders_for_exec_algorithm(
        &exec_algorithm_id,
        None,
        None,
        None,
        None,
        None,
    ));
    let exec_spawn_order_ids = order_id_set(&cache.orders_for_exec_spawn(&exec_spawn_id));
    let open_position_ids = cache.position_open_ids(None, None, None, None);
    let closed_position_ids = cache.position_closed_ids(None, None, None, None);
    let open_venue_order_id = open_order.venue_order_id().unwrap();

    cache.clear_index();
    cache.build_index();

    assert_eq!(
        cache
            .client_order_ids(None, None, None, None)
            .into_iter()
            .collect::<AHashSet<_>>(),
        order_ids
    );
    assert_eq!(
        order_id_set(&cache.orders_open(None, None, None, None, None)),
        open_order_ids
    );
    assert_eq!(
        order_id_set(&cache.orders_closed(None, None, None, None, None)),
        closed_order_ids
    );
    assert_eq!(
        order_id_set(&cache.orders_active_local(None, None, None, None, None)),
        active_order_ids
    );
    assert_eq!(
        order_id_set(&cache.orders_emulated(None, None, None, None, None)),
        emulated_order_ids
    );
    assert_eq!(
        order_id_set(&cache.orders_inflight(None, None, None, None, None)),
        inflight_order_ids
    );
    assert_eq!(
        order_id_set(&cache.orders_for_exec_algorithm(
            &exec_algorithm_id,
            None,
            None,
            None,
            None,
            None,
        )),
        exec_algorithm_order_ids
    );
    assert_eq!(
        order_id_set(&cache.orders_for_exec_spawn(&exec_spawn_id)),
        exec_spawn_order_ids
    );
    assert_eq!(
        cache.position_open_ids(None, None, None, None),
        open_position_ids
    );
    assert_eq!(
        cache.position_closed_ids(None, None, None, None),
        closed_position_ids
    );
    assert_eq!(
        cache.account_for_venue(&account_venue).unwrap().id(),
        account_id
    );
    assert_eq!(
        cache.client_order_id(&open_venue_order_id),
        Some(&open_order.client_order_id())
    );
    assert_eq!(
        cache.venue_order_id(&open_order.client_order_id()),
        Some(&open_venue_order_id)
    );
    assert_eq!(
        cache.strategy_id_for_order(&open_order.client_order_id()),
        Some(&strategy_id)
    );
    assert_eq!(
        cache.strategy_id_for_position(&open_position_id),
        Some(&open_position.strategy_id)
    );
    assert_eq!(cache.oms_type(&open_position_id), Some(OmsType::Hedging));
    assert_eq!(cache.oms_type(&closed_position_id), Some(OmsType::Netting));
    assert!(cache.check_integrity());

    futures::executor::block_on(cache.cache_all()).expect("cache all");
    cache.build_index();

    assert!(cache.client_order_ids(None, None, None, None).is_empty());
    assert!(
        cache
            .client_order_ids_open(None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .client_order_ids_closed(None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .client_order_ids_active_local(None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .client_order_ids_emulated(None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .client_order_ids_inflight(None, None, None, None)
            .is_empty()
    );
    assert!(cache.position_ids(None, None, None, None).is_empty());
    assert!(cache.position_open_ids(None, None, None, None).is_empty());
    assert!(cache.position_closed_ids(None, None, None, None).is_empty());
    assert!(cache.check_integrity());
}

#[rstest]
fn test_oms_type_returns_actual_position_oms(mut cache: Cache) {
    let position = snapshot_test_position();
    let position_id = position.id;

    cache.add_position(&position, OmsType::Hedging).unwrap();

    assert_eq!(cache.oms_type(&position_id), Some(OmsType::Hedging));

    cache.clear_index();
    cache.build_index();

    assert_eq!(cache.oms_type(&position_id), Some(OmsType::Hedging));
}

#[rstest]
#[case::infer_netting(OmsType::Unspecified, true, OmsType::Netting)]
#[case::preserve_hedging(OmsType::Hedging, true, OmsType::Hedging)]
#[case::unknown(OmsType::Unspecified, false, OmsType::Unspecified)]
fn test_add_position_resolves_unspecified_oms(
    #[case] oms_type: OmsType,
    #[case] canonical_id: bool,
    #[case] expected: OmsType,
    #[values(false, true)] orderless: bool,
) {
    let mut position = snapshot_test_position();
    if canonical_id {
        position.id = PositionId::new(format!(
            "{}-{}",
            position.instrument_id, position.strategy_id
        ));
    }

    let mut cache = Cache::default();
    if orderless {
        cache
            .add_position_without_order(&position, oms_type)
            .unwrap();
    } else {
        cache.add_position(&position, oms_type).unwrap();
    }

    assert_eq!(cache.oms_type(&position.id), Some(expected));

    cache.clear_index();
    cache.build_index();

    assert_eq!(cache.oms_type(&position.id), Some(expected));
}

#[rstest]
fn test_cache_positions_loads_persisted_position_oms() {
    let position = snapshot_test_position();
    let position_id = position.id;
    let database = SnapshotBlobTestDatabase::with_position_oms(position, OmsType::Hedging);
    let mut cache = Cache::default();
    cache.set_database(Box::new(database));

    futures::executor::block_on(cache.cache_positions()).unwrap();

    assert_eq!(cache.oms_type(&position_id), Some(OmsType::Hedging));
}

#[rstest]
fn test_cache_all_reads_oms_after_positions() {
    let (database, calls) = SnapshotBlobTestDatabase::database_recorder();
    let mut cache = Cache::new(None, Some(Box::new(database)));

    futures::executor::block_on(cache.cache_all()).unwrap();

    assert_eq!(calls.lock().recovery_reads, ["load_all", "load"]);
}

#[rstest]
fn test_cache_positions_without_persisted_oms_remains_unspecified() {
    let position = snapshot_test_position();
    let position_id = position.id;

    let database = SnapshotBlobTestDatabase {
        positions: AHashMap::from([(position_id, position)]),
        ..Default::default()
    };

    let mut cache = Cache::default();
    cache.set_database(Box::new(database));

    futures::executor::block_on(cache.cache_positions()).unwrap();

    assert_eq!(cache.oms_type(&position_id), None);
}

#[rstest]
#[case::inferred(None, OmsType::Netting)]
#[case::persisted_unspecified(Some(OmsType::Unspecified), OmsType::Unspecified)]
fn test_cache_positions_resolves_legacy_strategy_oms(
    #[case] metadata: Option<OmsType>,
    #[case] expected: OmsType,
) {
    let mut position = snapshot_test_position();

    position.id = PositionId::new(format!(
        "{}-{}",
        position.instrument_id, position.strategy_id
    ));

    let position_id = position.id;
    let database = if let Some(oms_type) = metadata {
        SnapshotBlobTestDatabase::with_position_oms(position, oms_type)
    } else {
        SnapshotBlobTestDatabase {
            positions: AHashMap::from([(position_id, position)]),
            ..Default::default()
        }
    };

    let mut cache = Cache::default();
    cache.set_database(Box::new(database));

    futures::executor::block_on(cache.cache_positions()).unwrap();

    assert_eq!(cache.oms_type(&position_id), Some(expected));
}

#[rstest]
#[case::missing_metadata(false, None, OmsType::Netting)]
#[case::explicit_hedging(false, Some(OmsType::Hedging), OmsType::Hedging)]
#[case::legacy_unspecified(true, Some(OmsType::Unspecified), OmsType::Netting)]
#[case::legacy_hedging(true, Some(OmsType::Hedging), OmsType::Hedging)]
fn test_cache_restores_external_netting_oms(
    #[case] legacy: bool,
    #[case] metadata: Option<OmsType>,
    #[case] expected: OmsType,
) {
    let mut cache = Cache::default();
    let mut position = snapshot_test_position();
    position.strategy_id = StrategyId::external();
    let instrument_id = position.instrument_id;
    let account_id = position.account_id;

    let position_id = if legacy {
        PositionId::new(format!("{instrument_id}-EXTERNAL"))
    } else {
        cache
            .external_netting_position_id(instrument_id, account_id)
            .unwrap()
    };

    position.id = position_id;
    cache.add_position(&position, OmsType::Unspecified).unwrap();
    assert_eq!(cache.oms_type(&position_id), Some(OmsType::Netting));

    let database = if let Some(oms_type) = metadata {
        SnapshotBlobTestDatabase::with_position_oms(position, oms_type)
    } else {
        SnapshotBlobTestDatabase {
            positions: AHashMap::from([(position_id, position)]),
            ..Default::default()
        }
    };

    let mut restored = Cache::default();
    restored.set_database(Box::new(database));
    futures::executor::block_on(restored.cache_positions()).unwrap();
    assert_eq!(restored.oms_type(&position_id), Some(expected));

    if expected == OmsType::Netting {
        assert_eq!(
            restored.external_netting_position_id(instrument_id, account_id),
            Some(position_id),
        );
    }
}

#[rstest]
#[case::futures("BROKERA-001", "ESZ21", "XCME", "BROKERA-001:ESZ21.XCME-EXTERNAL")]
#[case::symbol_hyphen(
    "BROKERA-001",
    "BTCUSDT-PERP",
    "BINANCE",
    "BROKERA-001:BTCUSDT-PERP.BINANCE-EXTERNAL"
)]
#[case::account_colon("A-B:C", "D", "V", "A-B%3AC:D.V-EXTERNAL")]
#[case::symbol_colon("A-B", "C:D", "V", "A-B:C%3AD.V-EXTERNAL")]
#[case::symbol_dot("A-B", "C.D", "V", "A-B:C%2ED.V-EXTERNAL")]
#[case::venue_dot("A-B", "C", "D.V", "A-B:C.D%2EV-EXTERNAL")]
#[case::literal_escape("A-B", "C%2ED", "V", "A-B:C%252ED.V-EXTERNAL")]
#[case::account_dot_venue_hyphen("A.B-C", "D", "V-1", "A%2EB-C:D.V%2D1-EXTERNAL")]
#[case::virtual_prefix("P-001", "ESZ21", "XCME", "P%2D001:ESZ21.XCME-EXTERNAL")]
fn test_scoped_external_netting_id_preserves_field_boundaries(
    #[case] account: &str,
    #[case] symbol: &str,
    #[case] venue: &str,
    #[case] expected: &str,
) {
    let cache = Cache::default();
    let instrument_id = InstrumentId::new(Symbol::from(symbol), Venue::from(venue));
    let account_id = AccountId::from(account);

    assert_eq!(
        cache.external_netting_position_id(instrument_id, account_id),
        Some(PositionId::from(expected)),
    );
}

#[rstest]
fn test_scoped_external_netting_id_can_publish_snapshot_topic() {
    let cache = Cache::default();
    let position_id = cache
        .external_netting_position_id(
            InstrumentId::from("ESZ21.XCME"),
            AccountId::from("BROKERA-DESK?1*"),
        )
        .unwrap();
    let topic = MessagingSwitchboard::default().get_snapshot_position_topic(position_id);

    assert_eq!(
        topic.as_str(),
        "snapshots.position.BROKERA-DESK%3F1%2A:ESZ21.XCME-EXTERNAL"
    );
}

#[rstest]
#[case::foreign_legacy(
    true,
    Some(AccountId::from("SIM-LEGACY-OWNER")),
    OmsType::Netting,
    false
)]
#[case::missing_scoped(false, None, OmsType::Netting, false)]
#[case::owned_scoped(false, Some(AccountId::test_default()), OmsType::Netting, true)]
#[case::owned_legacy(true, Some(AccountId::test_default()), OmsType::Netting, true)]
#[case::unrelated_legacy_hedge(true, Some(AccountId::test_default()), OmsType::Hedging, false)]
fn test_external_netting_reload_validates_oto_position(
    #[case] legacy: bool,
    #[case] owner: Option<AccountId>,
    #[case] oms_type: OmsType,
    #[case] restore_link: bool,
    #[values(false, true)] orders_first: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let strategy_id = StrategyId::external();
    let child_id = ClientOrderId::from("OTO-CHILD");
    let own_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .strategy_id(strategy_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(10_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .build();
    let mut own_order = TestOrderStubs::make_accepted_order(&own_order);

    let position_id = if legacy {
        super::legacy_external_netting_position_id(instrument.id())
    } else {
        super::external_netting_position_id(instrument.id(), own_order.account_id().unwrap())
    };

    let projected = OrderFilledTestBuilder::new(&own_order, &instrument)
        .position_id(position_id)
        .last_qty(Quantity::from(4_000))
        .build();
    own_order.apply(projected).unwrap();
    let client_order_id = own_order.client_order_id();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(child_id)
        .parent_order_id(client_order_id)
        .instrument_id(instrument.id())
        .strategy_id(strategy_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(10_000))
        .price(Price::from("1.10000"))
        .build();

    let mut database = owner.map_or_default(|account_id| {
        let fill = OrderFilledSpec::builder()
            .instrument_id(instrument.id())
            .strategy_id(strategy_id)
            .account_id(account_id)
            .client_order_id(ClientOrderId::from("LEGACY-OPEN"))
            .position_id(position_id)
            .last_qty(Quantity::from(2_000))
            .last_px(Price::from("1.00000"))
            .currency(Currency::USD())
            .build();
        SnapshotBlobTestDatabase::with_position_oms(Position::new(&instrument, fill), oms_type)
    });

    database.orders = AHashMap::from([(client_order_id, own_order), (child_id, child)]);

    let mut cache = Cache::new(None, Some(Box::new(database)));
    futures::executor::block_on(async {
        if orders_first {
            cache.cache_orders().await.unwrap();
            assert_eq!(cache.position_id(&child_id), None);
            cache.cache_positions().await.unwrap();
        } else {
            cache.reload().await.unwrap();
        }
    });

    cache.build_index();

    assert_eq!(
        cache.order_ref(&client_order_id).unwrap().position_id(),
        Some(position_id)
    );
    let expected = restore_link.then_some(position_id);
    assert_eq!(cache.position_id(&client_order_id), expected.as_ref());
    assert_eq!(cache.order_ref(&child_id).unwrap().position_id(), expected);
    assert_eq!(cache.position_id(&child_id), expected.as_ref());
    assert_eq!(
        cache
            .position_ref(&position_id)
            .map(|position| position.account_id),
        owner
    );
}

#[rstest]
fn test_external_hedging_reload_recovers_filled_order_for_external_spelling(
    #[values(false, true)] legacy: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .strategy_id(StrategyId::external())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(4_000))
        .build();
    let mut order = TestOrderStubs::make_accepted_order(&order);
    let account_id = order.account_id().unwrap();

    let position_id = if legacy {
        super::legacy_external_netting_position_id(instrument.id())
    } else {
        super::external_netting_position_id(instrument.id(), account_id)
    };

    let event = OrderFilledTestBuilder::new(&order, &instrument)
        .position_id(position_id)
        .build();

    let OrderEventAny::Filled(fill) = &event else {
        panic!("Expected a fill");
    };

    let position = Position::new(&instrument, fill.clone());
    order.apply(event).unwrap();
    let order_id = order.client_order_id();

    let mut database = SnapshotBlobTestDatabase::with_position_oms(position, OmsType::Hedging);
    database.orders.insert(order_id, order);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    futures::executor::block_on(cache.reload()).unwrap();
    cache.build_index();

    assert_eq!(cache.oms_type(&position_id), Some(OmsType::Hedging));
    assert_eq!(cache.position_id(&order_id), Some(&position_id));
}

#[rstest]
fn test_scoped_external_netting_id_rejects_legacy_position_for_another_instrument() {
    let mut cache = Cache::default();
    let account_id = AccountId::from("BROKERA-001");
    let instrument_id = InstrumentId::from("ESZ21.XCME");
    let mut legacy_instrument = futures_contract_es(None, None);
    legacy_instrument.id = InstrumentId::from("BROKERA-001:ESZ21.XCME");
    let legacy_instrument = InstrumentAny::FuturesContract(legacy_instrument);
    let legacy_id = PositionId::new(format!("{}-EXTERNAL", legacy_instrument.id()));
    let fill = OrderFilledSpec::builder()
        .account_id(account_id)
        .strategy_id(StrategyId::external())
        .instrument_id(legacy_instrument.id())
        .position_id(legacy_id)
        .last_qty(Quantity::from(1))
        .last_px(Price::from("4500.25"))
        .currency(Currency::USD())
        .build();
    let position = Position::new(&legacy_instrument, fill);
    cache.add_position(&position, OmsType::Netting).unwrap();

    assert_eq!(
        cache.external_netting_position_id(instrument_id, account_id),
        None
    );
    assert_eq!(
        cache.external_netting_position_id(legacy_instrument.id(), account_id),
        Some(legacy_id),
    );
}

#[rstest]
fn test_external_netting_leaves_two_open_positions_unresolved() {
    let mut cache = Cache::default();
    let mut scoped = snapshot_test_position();
    scoped.strategy_id = StrategyId::external();
    scoped.id = cache
        .external_netting_position_id(scoped.instrument_id, scoped.account_id)
        .unwrap();
    cache.add_position(&scoped, OmsType::Netting).unwrap();
    let mut legacy = scoped.clone();
    legacy.id = PositionId::new(format!("{}-EXTERNAL", scoped.instrument_id));
    legacy.opening_order_id = ClientOrderId::from("LEGACY-OPEN");
    cache.add_position(&legacy, OmsType::Netting).unwrap();
    cache.clear_index();
    cache.build_index();

    assert_eq!(
        cache.external_netting_position_id(scoped.instrument_id, scoped.account_id),
        None,
    );
}

#[rstest]
fn test_cache_positions_skips_malformed_position_oms() {
    let position = snapshot_test_position();
    let position_id = position.id;

    let database = SnapshotBlobTestDatabase {
        general: AHashMap::from([(
            super::position_oms_key(position_id),
            Bytes::from_static(b"invalid"),
        )]),
        positions: AHashMap::from([(position_id, position)]),
        ..Default::default()
    };

    let mut cache = Cache::default();
    cache.set_database(Box::new(database));

    futures::executor::block_on(cache.cache_positions()).unwrap();

    assert_eq!(cache.oms_type(&position_id), None);
}

#[rstest]
fn test_check_integrity_when_empty(mut cache: Cache) {
    let result = cache.check_integrity();
    assert!(result);
}

#[derive(Clone, Copy)]
enum IntegrityCorruption {
    AccountForward,
    OrderForward,
    OrderReverse,
    PositionForward,
    PositionReverse,
}

#[rstest]
#[case::account_forward(IntegrityCorruption::AccountForward)]
#[case::order_forward(IntegrityCorruption::OrderForward)]
#[case::order_reverse(IntegrityCorruption::OrderReverse)]
#[case::position_forward(IntegrityCorruption::PositionForward)]
#[case::position_reverse(IntegrityCorruption::PositionReverse)]
fn test_check_integrity_detects_missing_or_stale_index_entries(
    mut cache: Cache,
    #[case] corruption: IntegrityCorruption,
) {
    let account = AccountAny::default();
    let account_id = account.id();
    let account_venue = account_id.get_issuer();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    let position = snapshot_test_position();
    let position_id = position.id;

    cache.add_account(account).unwrap();
    cache.add_order(order, None, None, false).unwrap();
    cache
        .add_position_without_order(&position, OmsType::Netting)
        .unwrap();
    assert!(cache.check_integrity());

    match corruption {
        IntegrityCorruption::AccountForward => {
            cache.index.venue_accounts.remove(&account_venue);
        }
        IntegrityCorruption::OrderForward => {
            cache.index.order_strategy.remove(&client_order_id);
        }
        IntegrityCorruption::OrderReverse => {
            cache
                .index
                .orders
                .insert(ClientOrderId::from("O-INTEGRITY-STALE"));
        }
        IntegrityCorruption::PositionForward => {
            cache.index.position_strategy.remove(&position_id);
        }
        IntegrityCorruption::PositionReverse => {
            cache
                .index
                .positions
                .insert(PositionId::from("P-INTEGRITY-STALE"));
        }
    }

    assert!(!cache.check_integrity());
}

#[rstest]
#[case::venue_accounts(|cache: &mut Cache| {
    let account_id = AccountId::from("STALE-001");
    let venue = account_id.get_issuer();
    cache.index.venue_accounts.entry(venue).or_default().insert(account_id);
})]
#[case::venue_order_ids(|cache: &mut Cache| {
    let client_order_id = ClientOrderId::from("O-STALE");
    cache.index.venue_order_ids.insert(VenueOrderId::from("V-STALE"), client_order_id);
})]
#[case::client_order_ids(|cache: &mut Cache| {
    let venue_order_id = VenueOrderId::from("V-STALE");
    cache.index.client_order_ids.insert(ClientOrderId::from("O-STALE"), venue_order_id);
})]
#[case::order_position(|cache: &mut Cache| {
    let position_id = PositionId::from("P-STALE");
    cache.index.order_position.insert(ClientOrderId::from("O-STALE"), position_id);
})]
#[case::order_strategy(|cache: &mut Cache| {
    let strategy_id = StrategyId::from("S-STALE");
    cache.index.order_strategy.insert(ClientOrderId::from("O-STALE"), strategy_id);
})]
#[case::position_strategy(|cache: &mut Cache| {
    let strategy_id = StrategyId::from("S-STALE");
    cache.index.position_strategy.insert(PositionId::from("P-STALE"), strategy_id);
})]
#[case::position_orders(|cache: &mut Cache| {
    cache.index.position_orders.entry(PositionId::from("P-STALE")).or_default();
})]
#[case::strategy_orders(|cache: &mut Cache| {
    let strategy_orders = cache.index.strategy_orders.entry(StrategyId::from("S-STALE"));
    strategy_orders.or_default().insert(ClientOrderId::from("O-STALE"));
})]
#[case::strategy_positions(|cache: &mut Cache| {
    let strategy_positions = cache.index.strategy_positions.entry(StrategyId::from("S-STALE"));
    strategy_positions.or_default().insert(PositionId::from("P-STALE"));
})]
#[case::orders_emulated(|cache: &mut Cache| {
    cache.index.orders_emulated.insert(ClientOrderId::from("O-STALE"));
})]
#[case::orders_active_local(|cache: &mut Cache| {
    cache.index.orders_active_local.insert(ClientOrderId::from("O-STALE"));
})]
#[case::orders_inflight(|cache: &mut Cache| {
    cache.index.orders_inflight.insert(ClientOrderId::from("O-STALE"));
})]
#[case::orders_open(|cache: &mut Cache| {
    cache.index.orders_open.insert(ClientOrderId::from("O-STALE"));
})]
#[case::orders_closed(|cache: &mut Cache| {
    cache.index.orders_closed.insert(ClientOrderId::from("O-STALE"));
})]
#[case::positions_open(|cache: &mut Cache| {
    cache.index.positions_open.insert(PositionId::from("P-STALE"));
})]
#[case::positions_closed(|cache: &mut Cache| {
    cache.index.positions_closed.insert(PositionId::from("P-STALE"));
})]
#[case::exec_algorithms(|cache: &mut Cache| {
    cache.index.exec_algorithms.insert(ExecAlgorithmId::from("STALE"));
})]
fn test_check_integrity_detects_stale_index_entry(
    mut cache: Cache,
    #[case] corrupt: fn(&mut Cache),
) {
    corrupt(&mut cache);

    assert!(!cache.check_integrity());
}

#[rstest]
fn test_check_residuals_when_empty(cache: Cache) {
    let result = cache.check_residuals();
    assert!(!result);
}

#[rstest]
fn test_clear_index_when_empty(mut cache: Cache) {
    cache.clear_index();
}

#[rstest]
fn test_reset_when_empty(mut cache: Cache) {
    cache.reset();
}

#[rstest]
#[case(true, false)]
#[case(false, true)]
fn test_reset_honors_drop_instruments_on_reset(
    audusd_sim: CurrencyPair,
    #[case] drop_on_reset: bool,
    #[case] retained: bool,
) {
    let config = CacheConfig::builder()
        .drop_instruments_on_reset(drop_on_reset)
        .build()
        .unwrap();
    let mut cache = Cache::new(Some(config), None);

    let instrument = InstrumentAny::CurrencyPair(audusd_sim.clone());
    cache.add_instrument(instrument).unwrap();
    assert!(cache.instrument(&audusd_sim.id).is_some());

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    cache.add_order(order, None, None, false).unwrap();
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);

    cache.reset();

    assert_eq!(cache.orders_total_count(None, None, None, None, None), 0);
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 0);
    assert_eq!(cache.instrument(&audusd_sim.id).is_some(), retained);
}

#[rstest]
#[case(PriceType::Bid)]
#[case(PriceType::Ask)]
#[case(PriceType::Mid)]
fn test_try_get_xrate_path_overflow_returns_error(#[case] price_type: PriceType) {
    let mut cache = Cache::default();
    let venue = Venue::from("SIM");
    let price = Price::from("1000000000");

    for symbol in ["EUR/USD", "USD/GBP", "GBP/AUD", "AUD/JPY"] {
        let instrument = default_fx_ccy(Symbol::from(symbol), Some(venue));
        let instrument_id = instrument.id;
        cache
            .add_instrument(InstrumentAny::CurrencyPair(instrument))
            .unwrap();

        let quote = QuoteTick::new(
            instrument_id,
            price,
            price,
            Quantity::from("1"),
            Quantity::from("2"),
            UnixNanos::from(1),
            UnixNanos::from(2),
        );

        cache.add_quote(quote).unwrap();
    }

    let result = cache.try_get_xrate(venue, Currency::EUR(), Currency::JPY(), price_type);

    assert_eq!(
        result.unwrap_err().to_string(),
        "No representable exchange rate from EUR to JPY"
    );
}

#[rstest]
#[case(PriceType::Bid)]
#[case(PriceType::Ask)]
#[case(PriceType::Mid)]
fn test_try_get_xrate_path_overflow_uses_alternate_route(#[case] price_type: PriceType) {
    let mut cache = Cache::default();
    let venue = Venue::from("SIM");
    for (symbol, rate) in [
        ("EUR/USD", "1000000000"),
        ("USD/GBP", "1000000000"),
        ("GBP/AUD", "1000000000"),
        ("AUD/JPY", "1000000000"),
        ("EUR/ZAR", "2"),
        ("ZAR/JPY", "3"),
    ] {
        let instrument = default_fx_ccy(Symbol::from(symbol), Some(venue));
        let instrument_id = instrument.id;
        cache
            .add_instrument(InstrumentAny::CurrencyPair(instrument))
            .unwrap();
        cache
            .add_quote(QuoteTick::new(
                instrument_id,
                Price::from(rate),
                Price::from(rate),
                Quantity::from("1"),
                Quantity::from("2"),
                UnixNanos::from(1),
                UnixNanos::from(2),
            ))
            .unwrap();
    }

    let result = cache.try_get_xrate(venue, Currency::EUR(), Currency::JPY(), price_type);

    assert_eq!(result.unwrap(), Some(dec!(6)));
}

#[rstest]
#[case(PriceType::Bid, "1", "5")]
#[case(PriceType::Ask, "1", "5")]
#[case(PriceType::Mid, "1", "5")]
#[case(PriceType::Bid, "2000000000", "1")]
#[case(PriceType::Ask, "2000000000", "1")]
#[case(PriceType::Mid, "2000000000", "1")]
fn test_try_get_xrate_path_overflow_uses_alternate_quote(
    #[case] price_type: PriceType,
    #[case] alternate_rate: &str,
    #[case] perpetual_rate: &str,
) {
    let mut cache = Cache::default();
    let venue = Venue::from("SIM");
    for (symbol, rate) in [
        ("EUR/USD", "1000000000"),
        ("USD/GBP", "1000000000"),
        ("GBP/AUD", "1000000000"),
        ("AUD/JPY", "1000000000"),
    ] {
        let mut instrument = default_fx_ccy(Symbol::from(symbol), Some(venue));
        if symbol == "EUR/USD" {
            instrument.id = InstrumentId::from("EUR/USD-0.SIM");
        }

        let instrument_id = instrument.id;
        cache
            .add_instrument(InstrumentAny::CurrencyPair(instrument))
            .unwrap();
        cache
            .add_quote(QuoteTick::new(
                instrument_id,
                Price::from(rate),
                Price::from(rate),
                Quantity::from("1"),
                Quantity::from("2"),
                UnixNanos::from(1),
                UnixNanos::from(2),
            ))
            .unwrap();
    }

    let mut alternate = default_fx_ccy(Symbol::from("EUR/USD"), Some(venue));
    alternate.id = InstrumentId::from("EUR/USD-1.SIM");
    let alternate_id = alternate.id;
    cache
        .add_instrument(InstrumentAny::CurrencyPair(alternate))
        .unwrap();
    cache
        .add_quote(QuoteTick::new(
            alternate_id,
            Price::from(alternate_rate),
            Price::from(alternate_rate),
            Quantity::from("1"),
            Quantity::from("2"),
            UnixNanos::from(1),
            UnixNanos::from(2),
        ))
        .unwrap();

    let mut perpetual = crypto_perpetual_ethusdt();
    perpetual.id = InstrumentId::from("AUDJPY-PERP.SIM");
    perpetual.base_currency = Currency::AUD();
    perpetual.quote_currency = Currency::JPY();
    let perpetual_id = perpetual.id;
    cache
        .add_instrument(InstrumentAny::CryptoPerpetual(perpetual))
        .unwrap();
    cache
        .add_quote(QuoteTick::new(
            perpetual_id,
            Price::from(perpetual_rate),
            Price::from(perpetual_rate),
            Quantity::from("1"),
            Quantity::from("2"),
            UnixNanos::from(1),
            UnixNanos::from(2),
        ))
        .unwrap();

    let result = cache.try_get_xrate(venue, Currency::EUR(), Currency::JPY(), price_type);

    assert_eq!(result.unwrap(), Some(dec!(1000000000000000000000000000)));
}

#[rstest]
#[case(PriceType::Bid)]
#[case(PriceType::Ask)]
#[case(PriceType::Mid)]
fn test_try_get_xrate_path_overflow_uses_two_alternate_quotes(#[case] price_type: PriceType) {
    let mut cache = Cache::default();
    let venue = Venue::from("SIM");
    for symbol in ["EUR/USD", "USD/GBP", "GBP/AUD", "AUD/ZAR", "ZAR/JPY"] {
        let mut instrument = default_fx_ccy(Symbol::from(symbol), Some(venue));
        if matches!(symbol, "EUR/USD" | "USD/GBP") {
            instrument.id = InstrumentId::from(format!("{symbol}-0.SIM"));
        }

        let instrument_id = instrument.id;
        cache
            .add_instrument(InstrumentAny::CurrencyPair(instrument))
            .unwrap();
        cache
            .add_quote(QuoteTick::new(
                instrument_id,
                Price::from("1000000000"),
                Price::from("1000000000"),
                Quantity::from("1"),
                Quantity::from("2"),
                UnixNanos::from(1),
                UnixNanos::from(2),
            ))
            .unwrap();
    }

    for symbol in ["EUR/USD", "USD/GBP"] {
        let mut instrument = default_fx_ccy(Symbol::from(symbol), Some(venue));
        instrument.id = InstrumentId::from(format!("{symbol}-1.SIM"));
        let instrument_id = instrument.id;
        cache
            .add_instrument(InstrumentAny::CurrencyPair(instrument))
            .unwrap();
        cache
            .add_quote(QuoteTick::new(
                instrument_id,
                Price::from("1"),
                Price::from("1"),
                Quantity::from("1"),
                Quantity::from("2"),
                UnixNanos::from(1),
                UnixNanos::from(2),
            ))
            .unwrap();
    }

    let result = cache.try_get_xrate(venue, Currency::EUR(), Currency::JPY(), price_type);

    assert_eq!(result.unwrap(), Some(dec!(1000000000000000000000000000)));
}

#[rstest]
#[case(PriceType::Last, "LAST")]
#[case(PriceType::Mark, "MARK")]
fn test_try_get_xrate_with_alternate_quote_rejects_price_type(
    #[case] price_type: PriceType,
    #[case] name: &str,
) {
    let mut cache = Cache::default();
    let venue = Venue::from("SIM");
    for (suffix, rate) in [("0", "2"), ("1", "3")] {
        let mut instrument = default_fx_ccy(Symbol::from("EUR/USD"), Some(venue));
        instrument.id = InstrumentId::from(format!("EUR/USD-{suffix}.SIM"));
        let instrument_id = instrument.id;
        cache
            .add_instrument(InstrumentAny::CurrencyPair(instrument))
            .unwrap();
        cache
            .add_quote(QuoteTick::new(
                instrument_id,
                Price::from(rate),
                Price::from(rate),
                Quantity::from("1"),
                Quantity::from("2"),
                UnixNanos::from(1),
                UnixNanos::from(2),
            ))
            .unwrap();
    }

    let result = cache.try_get_xrate(venue, Currency::EUR(), Currency::USD(), price_type);

    assert_eq!(
        result.unwrap_err().to_string(),
        format!("Invalid `price_type`, was '{name}'")
    );
}

#[rstest]
#[case(2000)]
#[case(1000)]
fn test_get_xrate_from_bars_selects_latest_bar_per_side(
    audusd_sim: CurrencyPair,
    #[case] ts_newer: u64,
) {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim.clone());
    cache.add_instrument(instrument).unwrap();

    let instrument_id = audusd_sim.id;
    let ts_older = UnixNanos::from(1000);
    let ts_newer = UnixNanos::from(ts_newer);

    let make_bar = |bar_type: BarType, close: &str, ts_init: UnixNanos| {
        Bar::new(
            bar_type,
            Price::from(close),
            Price::from(close),
            Price::from(close),
            Price::from(close),
            Quantity::from(100_000),
            ts_init,
            ts_init,
        )
    };

    // Newer timestamps win, with the bar type breaking timestamp ties
    let bid_type_old = BarType::from(format!("{instrument_id}-1-MINUTE-BID-EXTERNAL").as_str());
    let bid_type_new = BarType::from(format!("{instrument_id}-5-MINUTE-BID-EXTERNAL").as_str());
    let ask_type_old = BarType::from(format!("{instrument_id}-1-MINUTE-ASK-EXTERNAL").as_str());
    let ask_type_new = BarType::from(format!("{instrument_id}-5-MINUTE-ASK-EXTERNAL").as_str());

    cache
        .add_bar(make_bar(bid_type_old, "0.75000", ts_older))
        .unwrap();
    cache
        .add_bar(make_bar(bid_type_new, "0.80000", ts_newer))
        .unwrap();
    cache
        .add_bar(make_bar(ask_type_old, "0.75010", ts_older))
        .unwrap();
    cache
        .add_bar(make_bar(ask_type_new, "0.80010", ts_newer))
        .unwrap();

    let rate = cache.get_xrate(
        instrument_id.venue,
        Currency::AUD(),
        Currency::USD(),
        PriceType::Mid,
    );

    let bid_rate = cache.get_xrate(
        instrument_id.venue,
        Currency::AUD(),
        Currency::USD(),
        PriceType::Bid,
    );
    let ask_rate = cache.get_xrate(
        instrument_id.venue,
        Currency::AUD(),
        Currency::USD(),
        PriceType::Ask,
    );

    assert_eq!(rate, Some(dec!(0.80005)));
    assert_eq!(bid_rate, Some(dec!(0.80000)));
    assert_eq!(ask_rate, Some(dec!(0.80010)));
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_get_xrate_from_bars_keeps_instruments_and_sides_separate(#[case] reverse: bool) {
    let mut cache = Cache::default();
    let venue = Venue::from("SIM");
    let other_venue = Venue::from("OTHER");

    let [aud, eur, gbp, other_aud] = [
        ("AUD/USD", venue),
        ("EUR/USD", venue),
        ("GBP/USD", venue),
        ("AUD/USD", other_venue),
    ]
    .map(|(symbol, venue)| {
        let instrument = default_fx_ccy(Symbol::from(symbol), Some(venue));
        let id = instrument.id;
        cache
            .add_instrument(InstrumentAny::CurrencyPair(instrument))
            .unwrap();
        id
    });

    let mut bars = [
        (aud, "BID", "0.80000"),
        (aud, "ASK", "0.82000"),
        (eur, "BID", "1.10000"),
        (eur, "ASK", "1.14000"),
        (gbp, "BID", "1.30000"),
        (gbp, "LAST", "1.32000"),
        (other_aud, "BID", "0.90000"),
        (other_aud, "ASK", "0.94000"),
    ];

    if reverse {
        bars.reverse();
    }

    for (instrument_id, price_type, close) in bars {
        let bar_type =
            BarType::from(format!("{instrument_id}-1-MINUTE-{price_type}-EXTERNAL").as_str());
        let close = Price::from(close);
        cache
            .add_bar(Bar::new(
                bar_type,
                close,
                close,
                close,
                close,
                Quantity::from(100_000),
                UnixNanos::from(1000),
                UnixNanos::from(1000),
            ))
            .unwrap();
    }

    assert_eq!(
        cache.get_xrate(venue, Currency::AUD(), Currency::USD(), PriceType::Mid),
        Some(dec!(0.81)),
    );
    assert_eq!(
        cache.get_xrate(venue, Currency::EUR(), Currency::USD(), PriceType::Mid),
        Some(dec!(1.12)),
    );
    assert_eq!(
        cache.get_xrate(venue, Currency::GBP(), Currency::USD(), PriceType::Bid),
        None,
    );
    assert_eq!(
        cache.get_xrate(
            other_venue,
            Currency::AUD(),
            Currency::USD(),
            PriceType::Mid
        ),
        Some(dec!(0.92)),
    );
}

#[rstest]
#[case((0, 0, 0, 0))]
#[case((1, 2, 3, 4))]
#[case((5, 6, 7, 8))]
#[case((10, 20, 30, 40))]
fn test_get_xrate_builds_quote_keys_from_instrument_currencies(
    #[case] seeds: (u64, u64, u64, u64),
) {
    let mut cache = Cache {
        instruments: AHashMap::with_hasher(RandomState::with_seeds(
            seeds.0, seeds.1, seeds.2, seeds.3,
        )),
        ..Default::default()
    };

    let btcusdt = currency_pair_btcusdt();
    let mut btcusdt_perpetual = crypto_perpetual_ethusdt();
    btcusdt_perpetual.id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
    btcusdt_perpetual.base_currency = Currency::BTC();
    let mut btcusdt_no_quote = btcusdt.clone();
    btcusdt_no_quote.id = InstrumentId::from("BTCUSDT.BYBIT");
    let mut btcusdt_zero_quote = btcusdt.clone();
    btcusdt_zero_quote.id = InstrumentId::from("BTCUSDT.OKX");
    let mut btcusdt_zero_quote_unique = btcusdt.clone();
    btcusdt_zero_quote_unique.id = InstrumentId::from("BTCUSDT.KRAKEN");
    let mut btcusdt_perpetual_a = btcusdt_perpetual.clone();
    btcusdt_perpetual_a.id = InstrumentId::from("BTCUSDT-A.BYBIT");
    let mut btcusdt_perpetual_z = btcusdt_perpetual.clone();
    btcusdt_perpetual_z.id = InstrumentId::from("BTCUSDT-Z.BYBIT");
    let mut btcusdt_perpetual_okx = btcusdt_perpetual.clone();
    btcusdt_perpetual_okx.id = InstrumentId::from("BTCUSDT-PERP.OKX");
    let mut audusd = audusd_sim();
    audusd.id = InstrumentId::from("AUD/USD.BINANCE");
    let mut aapl = equity_aapl();
    aapl.id = InstrumentId::from("AAPL.BINANCE");

    cache
        .add_instrument(InstrumentAny::CurrencyPair(btcusdt.clone()))
        .unwrap();
    cache
        .add_instrument(InstrumentAny::CryptoPerpetual(btcusdt_perpetual.clone()))
        .unwrap();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(btcusdt_no_quote))
        .unwrap();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(btcusdt_zero_quote.clone()))
        .unwrap();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(
            btcusdt_zero_quote_unique.clone(),
        ))
        .unwrap();
    cache
        .add_instrument(InstrumentAny::CryptoPerpetual(btcusdt_perpetual_a.clone()))
        .unwrap();
    cache
        .add_instrument(InstrumentAny::CryptoPerpetual(btcusdt_perpetual_z.clone()))
        .unwrap();
    cache
        .add_instrument(InstrumentAny::CryptoPerpetual(
            btcusdt_perpetual_okx.clone(),
        ))
        .unwrap();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd.clone()))
        .unwrap();
    cache
        .add_instrument(InstrumentAny::Equity(aapl.clone()))
        .unwrap();

    let add_quote = |cache: &mut Cache, instrument_id, bid: &str, ask: &str| {
        cache
            .add_quote(QuoteTick {
                instrument_id,
                bid_price: Price::from(bid),
                ask_price: Price::from(ask),
                bid_size: Quantity::from(1),
                ask_size: Quantity::from(1),
                ..Default::default()
            })
            .unwrap();
    };

    add_quote(&mut cache, btcusdt.id, "4.00", "4.00");
    add_quote(&mut cache, btcusdt_perpetual.id, "5.00", "5.00");
    add_quote(&mut cache, btcusdt_perpetual_a.id, "6.00", "6.00");
    add_quote(&mut cache, btcusdt_perpetual_z.id, "7.00", "7.00");
    add_quote(&mut cache, btcusdt_zero_quote.id, "0.00", "0.00");
    add_quote(&mut cache, btcusdt_zero_quote_unique.id, "0.00", "9.00");
    add_quote(&mut cache, btcusdt_perpetual_okx.id, "8.00", "8.00");
    add_quote(&mut cache, audusd.id, "0.80000", "1.00000");
    add_quote(&mut cache, aapl.id, "200.00", "201.00");

    let venue = Venue::from("BINANCE");
    let (bid_quotes, ask_quotes, _) = cache.build_quote_table(&venue);

    assert_eq!(
        bid_quotes,
        AHashMap::from([
            (Ustr::from("BTC/USDT"), dec!(4.00)),
            (Ustr::from("AUD/USD"), dec!(0.80000)),
        ])
    );
    assert_eq!(
        ask_quotes,
        AHashMap::from([
            (Ustr::from("BTC/USDT"), dec!(4.00)),
            (Ustr::from("AUD/USD"), dec!(1.00000)),
        ])
    );
    assert_eq!(
        cache.get_xrate(venue, Currency::BTC(), Currency::USDT(), PriceType::Mid),
        Some(dec!(4.00))
    );
    assert_eq!(
        cache.get_xrate(venue, Currency::USDT(), Currency::BTC(), PriceType::Mid),
        Some(dec!(0.25))
    );
    assert_eq!(
        cache.get_xrate(venue, Currency::AUD(), Currency::USD(), PriceType::Mid),
        Some(dec!(0.90000))
    );

    let fallback_venue = Venue::from("BYBIT");
    assert_eq!(
        cache.get_xrate(
            fallback_venue,
            Currency::BTC(),
            Currency::USDT(),
            PriceType::Mid
        ),
        Some(dec!(6.00))
    );

    assert_eq!(
        cache.get_xrate(
            Venue::from("OKX"),
            Currency::BTC(),
            Currency::USDT(),
            PriceType::Mid
        ),
        Some(dec!(8.00))
    );

    assert_eq!(
        cache
            .try_get_xrate(
                Venue::from("KRAKEN"),
                Currency::BTC(),
                Currency::USDT(),
                PriceType::Mid
            )
            .unwrap(),
        None
    );
}

#[rstest]
#[case(false, true)]
#[case(true, false)]
fn test_get_xrate_after_reset_follows_instrument_lifecycle(
    audusd_sim: CurrencyPair,
    #[case] drop_on_reset: bool,
    #[case] xrate_available: bool,
) {
    let config = CacheConfig::builder()
        .drop_instruments_on_reset(drop_on_reset)
        .build()
        .unwrap();
    let mut cache = Cache::new(Some(config), None);

    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    cache.reset();

    let quote = QuoteTick {
        instrument_id: audusd_sim.id,
        bid_price: Price::from("0.80000"),
        ask_price: Price::from("0.80010"),
        bid_size: Quantity::from(1),
        ask_size: Quantity::from(1),
        ..Default::default()
    };

    cache.add_quote(quote).unwrap();

    let rate = cache.get_xrate(
        audusd_sim.id.venue,
        Currency::AUD(),
        Currency::USD(),
        PriceType::Mid,
    );

    if xrate_available {
        assert_eq!(rate, Some(dec!(0.80005)));
    } else {
        assert_eq!(rate, None);
    }
}

#[rstest]
fn test_reset_clears_mark_xrate_even_when_instruments_retained(audusd_sim: CurrencyPair) {
    let config = CacheConfig::builder()
        .drop_instruments_on_reset(false)
        .build()
        .unwrap();
    let mut cache = Cache::new(Some(config), None);

    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();
    cache.set_mark_xrate(Currency::AUD(), Currency::USD(), 0.80000);

    cache.reset();

    // Instruments are retained, but mark xrates are market state and always cleared
    assert!(cache.instrument(&audusd_sim.id).is_some());
    assert!(
        cache
            .get_mark_xrate(Currency::AUD(), Currency::USD())
            .is_none()
    );
}

#[rstest]
fn test_reset_clears_option_greeks_even_when_instruments_retained(audusd_sim: CurrencyPair) {
    let config = CacheConfig::builder()
        .drop_instruments_on_reset(false)
        .build()
        .unwrap();
    let mut cache = Cache::new(Some(config), None);

    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    let option_greeks = OptionGreeks {
        instrument_id: audusd_sim.id,
        convention: GreeksConvention::BlackScholes,
        greeks: OptionGreekValues {
            delta: 0.55,
            gamma: 0.03,
            vega: 0.12,
            theta: -0.05,
            rho: 0.01,
        },
        mark_iv: Some(0.25),
        bid_iv: Some(0.24),
        ask_iv: Some(0.26),
        underlying_price: Some(1.00020),
        open_interest: Some(1000.0),
        ts_event: UnixNanos::from(9),
        ts_init: UnixNanos::from(10),
    };

    cache.add_option_greeks(option_greeks);
    assert_eq!(cache.option_greeks(&audusd_sim.id), Some(&option_greeks));
    assert_eq!(
        cache.market_data_instrument_ids(),
        AHashSet::from([audusd_sim.id])
    );

    cache.reset();

    // Instruments are retained, but option greeks are market-derived state
    // and must not carry into the next run
    assert!(cache.instrument(&audusd_sim.id).is_some());
    assert!(cache.option_greeks(&audusd_sim.id).is_none());
}

#[rstest]
fn test_dispose_when_empty(mut cache: Cache) {
    cache.dispose();
}

#[rstest]
fn test_flush_db_when_empty(mut cache: Cache) {
    cache.flush_db().unwrap();
}

#[rstest]
fn test_flush_db_returns_database_error() {
    let mut cache = Cache::new(None, Some(Box::new(SnapshotBlobTestDatabase::fail_flush())));

    let error = cache.flush_db().unwrap_err();

    assert_eq!(error.to_string(), "flush failed");
}

#[rstest]
fn test_cache_general_when_no_database(mut cache: Cache) {
    assert!(cache.cache_general().is_ok());
}

#[rstest]
fn test_has_backing_reflects_injected_adapter() {
    let without = Cache::new(None, None);
    assert!(!without.has_backing());

    let with = Cache::new(None, Some(Box::new(SnapshotBlobTestDatabase::default())));
    assert!(with.has_backing());
}

#[rstest]
fn test_has_backing_after_set_database() {
    let mut cache = Cache::default();
    assert!(!cache.has_backing());

    cache.set_database(Box::new(SnapshotBlobTestDatabase::default()));
    assert!(cache.has_backing());
}

#[rstest]
fn test_cache_all_overwrites_instrument_closes() {
    let instrument_id = InstrumentId::from("BINARY-1.POLYMARKET");
    let cached = instrument_close_with_ts(instrument_id, 10);

    let persisted = InstrumentClose::new(
        instrument_id,
        Price::from("0.00000"),
        InstrumentCloseType::EndOfSession,
        UnixNanos::from(20),
        UnixNanos::from(21),
    );

    let database = SnapshotBlobTestDatabase {
        instrument_closes: Arc::new(Mutex::new(AHashMap::from([(instrument_id, persisted)]))),
        ..Default::default()
    };

    let mut cache = Cache::new(None, Some(Box::new(database)));
    cache.instrument_closes.insert(instrument_id, cached);

    futures::executor::block_on(cache.cache_all()).unwrap();

    assert_eq!(cache.instrument_close(&instrument_id), Some(&persisted));
}

#[rstest]
fn test_add_instrument_close_updates_memory_when_persistence_fails() {
    let close = instrument_close_with_ts(InstrumentId::from("BINARY-1.POLYMARKET"), 10);
    let database = SnapshotBlobTestDatabase::fail_add_instrument_close();
    let mut cache = Cache::new(None, Some(Box::new(database)));

    cache.add_instrument_close(close).unwrap();

    assert_eq!(cache.instrument_close(&close.instrument_id), Some(&close));
}

#[rstest]
fn test_add_instrument_close_replaces_memory_when_persistence_fails() {
    let instrument_id = InstrumentId::from("BINARY-1.POLYMARKET");
    let first = instrument_close_with_ts(instrument_id, 10);

    let replacement = InstrumentClose::new(
        instrument_id,
        Price::from("0.00000"),
        InstrumentCloseType::EndOfSession,
        UnixNanos::from(20),
        UnixNanos::from(21),
    );

    let instrument_closes = Arc::new(Mutex::new(AHashMap::from([(instrument_id, first)])));

    let database = SnapshotBlobTestDatabase {
        instrument_closes: Arc::clone(&instrument_closes),
        fail_add_instrument_close: true,
        ..Default::default()
    };

    let mut cache = Cache::new(None, Some(Box::new(database)));
    futures::executor::block_on(cache.cache_all()).unwrap();

    cache.add_instrument_close(replacement).unwrap();

    assert_eq!(cache.instrument_close(&instrument_id), Some(&replacement));
    assert_eq!(instrument_closes.lock().get(&instrument_id), Some(&first));
}

#[rstest]
fn test_add_instrument_close_persists_replacement() {
    let instrument_id = InstrumentId::from("BINARY-1.POLYMARKET");
    let first = instrument_close_with_ts(instrument_id, 10);

    let replacement = InstrumentClose::new(
        instrument_id,
        Price::from("0.00000"),
        InstrumentCloseType::EndOfSession,
        UnixNanos::from(20),
        UnixNanos::from(21),
    );

    let instrument_closes = Arc::new(Mutex::new(AHashMap::new()));

    let database = SnapshotBlobTestDatabase {
        instrument_closes: Arc::clone(&instrument_closes),
        ..Default::default()
    };

    let mut cache = Cache::new(None, Some(Box::new(database)));

    cache.add_instrument_close(first).unwrap();
    cache.add_instrument_close(replacement).unwrap();

    assert_eq!(cache.instrument_close(&instrument_id), Some(&replacement));
    assert_eq!(
        instrument_closes.lock().get(&instrument_id),
        Some(&replacement)
    );

    let database = SnapshotBlobTestDatabase {
        instrument_closes,
        ..Default::default()
    };

    let mut restored = Cache::new(None, Some(Box::new(database)));
    futures::executor::block_on(restored.cache_all()).unwrap();

    assert_eq!(
        restored.instrument_close(&instrument_id),
        Some(&replacement)
    );
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_greeks_and_yield_curves_survive_cache_restart(#[case] with_memory: bool) {
    let database = SnapshotBlobTestDatabase::default();
    let greeks = Arc::clone(&database.greeks);
    let curves = Arc::clone(&database.yield_curves);

    let config = CacheConfig {
        save_market_data: true,
        ..Default::default()
    };

    let mut cache = Cache::new(Some(config), Some(Box::new(database)));

    let expected_greeks = [
        persisted_greeks("SPY240315C00500000.OPRA", 1.0),
        persisted_greeks("SPY240315P00510000.OPRA", 2.0),
    ];

    let expected_curves = [
        YieldCurve::new(
            "USD".into(),
            vec![0.25, 0.5, 1.0],
            vec![0.03, 0.04, 0.05],
            101.into(),
            102.into(),
        ),
        YieldCurve::new(
            "EUR".into(),
            vec![0.75],
            vec![0.025],
            103.into(),
            104.into(),
        ),
    ];

    for value in &expected_greeks {
        cache.add_greeks(value.clone()).unwrap();
    }

    for value in &expected_curves {
        cache.add_yield_curve(value.clone()).unwrap();
    }

    drop(cache);

    let database = SnapshotBlobTestDatabase {
        greeks,
        yield_curves: curves,
        ..Default::default()
    };

    let mut restored = Cache::new(None, Some(Box::new(database)));

    if with_memory {
        let stale = persisted_greeks("STALE.OPRA", 4.0);
        restored.greeks.insert(stale.instrument_id, stale);
        restored.yield_curves.insert(
            "STALE".into(),
            YieldCurve::new("STALE".into(), vec![1.0], vec![0.09], 91.into(), 92.into()),
        );
    }

    futures::executor::block_on(restored.cache_all()).unwrap();

    assert_eq!(restored.greeks.len(), 2);
    assert_eq!(restored.yield_curves.len(), 2);

    for value in expected_greeks {
        assert_eq!(restored.greeks(&value.instrument_id), Some(value));
    }

    for value in expected_curves {
        assert_eq!(restored.yield_curves.get(&value.curve_name), Some(&value));
    }

    assert_eq!(restored.yield_curve("USD").unwrap()(0.5), 0.04);
    assert_eq!(restored.yield_curve("EUR").unwrap()(0.5), 0.025);
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_greeks_and_yield_curve_write_failure_keeps_memory_updates(#[case] replace: bool) {
    let database = SnapshotBlobTestDatabase {
        fail_market_data: true,
        ..Default::default()
    };

    let greeks = Arc::clone(&database.greeks);
    let curves = Arc::clone(&database.yield_curves);

    let config = CacheConfig {
        save_market_data: true,
        ..Default::default()
    };

    let mut cache = Cache::new(Some(config), Some(Box::new(database)));
    let first = persisted_greeks("SPY240315C00500000.OPRA", 1.0);
    let curve = YieldCurve::new("USD".into(), vec![1.0], vec![0.04], 11.into(), 12.into());

    if replace {
        cache.greeks.insert(first.instrument_id, first.clone());
        cache.yield_curves.insert(curve.curve_name.clone(), curve);
    }

    cache
        .add_greeks(persisted_greeks("SPY240315C00500000.OPRA", 2.0))
        .unwrap();
    cache
        .add_yield_curve(YieldCurve::new(
            "USD".into(),
            vec![2.0],
            vec![0.06],
            21.into(),
            22.into(),
        ))
        .unwrap();

    assert_eq!(
        cache.greeks,
        AHashMap::from([(
            first.instrument_id,
            persisted_greeks("SPY240315C00500000.OPRA", 2.0)
        )])
    );
    assert_eq!(
        cache.yield_curves,
        AHashMap::from([(
            "USD".to_string(),
            YieldCurve::new("USD".into(), vec![2.0], vec![0.06], 21.into(), 22.into())
        )])
    );
    assert!(greeks.lock().is_empty());
    assert!(curves.lock().is_empty());
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_greeks_and_yield_curves_remain_memory_only(#[case] with_database: bool) {
    let database = SnapshotBlobTestDatabase {
        fail_market_data: true,
        ..Default::default()
    };

    let database = with_database.then(|| Box::new(database) as Box<dyn CacheDatabaseAdapter>);
    let mut cache = Cache::new(None, database);
    let greeks = persisted_greeks("SPY240315C00500000.OPRA", 3.0);
    let curve = YieldCurve::new("GBP".into(), vec![1.0], vec![0.035], 31.into(), 32.into());

    cache.add_greeks(greeks.clone()).unwrap();
    cache.add_yield_curve(curve.clone()).unwrap();

    assert_eq!(cache.greeks(&greeks.instrument_id), Some(greeks));
    assert_eq!(cache.yield_curve_ref("GBP"), Some(&curve));
    assert_eq!(cache.yield_curves().collect::<Vec<_>>(), vec![&curve]);
    assert_eq!(
        cache.market_data_instrument_ids(),
        AHashSet::from([InstrumentId::from("SPY240315C00500000.OPRA")])
    );
}

#[rstest]
fn test_cache_all_rejects_invalid_persisted_yield_curve() {
    let curve = YieldCurve::new("USD".into(), vec![], vec![], 41.into(), 42.into());

    let database = SnapshotBlobTestDatabase {
        yield_curves: Arc::new(Mutex::new(AHashMap::from([("USD".into(), curve)]))),
        ..Default::default()
    };

    let mut cache = Cache::new(None, Some(Box::new(database)));
    let error = futures::executor::block_on(cache.cache_all()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("one rate or at least three points")
    );
    assert!(cache.yield_curves.is_empty());
}

fn persisted_greeks(instrument: &str, scale: f64) -> GreeksData {
    GreeksData::new(
        InstrumentId::from(instrument),
        scale == 1.0,
        500.0 * scale,
        20270315,
        40,
        0.125 * scale,
        100.0,
        2.0 * scale,
        510.0 * scale,
        0.035 * scale,
        0.015 * scale,
        0.25 * scale,
        12.5 * scale,
        18.75 * scale,
        OptionGreekValues {
            delta: 0.625 * scale,
            gamma: 0.0125 * scale,
            vega: 2.5 * scale,
            theta: -0.125 * scale,
            rho: 0.375 * scale,
        },
        0.75 / scale,
        1_800_000_000_123_456_789_u64.into(),
        1_800_000_000_987_654_321_u64.into(),
    )
}

#[rstest]
fn test_add_yield_curve_rejects_curve_get_rate_cannot_evaluate(mut cache: Cache) {
    let valid = YieldCurve::new(
        "USD".to_string(),
        vec![0.0],
        vec![0.04],
        UnixNanos::from(1),
        UnixNanos::from(1),
    );

    let invalid = YieldCurve::new(
        "USD".to_string(),
        vec![],
        vec![],
        UnixNanos::from(2),
        UnixNanos::from(2),
    );

    cache.add_yield_curve(valid).unwrap();

    let error = cache.add_yield_curve(invalid).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("one rate or at least three points")
    );
    assert_eq!(cache.yield_curve("USD").unwrap()(1.0), 0.04);
}

// -- EXECUTION -------------------------------------------------------------------------------

#[rstest]
fn test_cache_orders_when_no_database(mut cache: Cache) {
    assert!(futures::executor::block_on(cache.cache_orders()).is_ok());
}

#[rstest]
fn test_cache_all_filters_legacy_order_position_without_backing_order(audusd_sim: CurrencyPair) {
    let valid_order_id = ClientOrderId::from("O-VALID");
    let stale_order_id = ClientOrderId::from("SPREAD-LEG-STALE");
    let valid_position_id = PositionId::from("P-VALID");
    let stale_position_id = PositionId::from("P-STALE");
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(valid_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    order.set_position_id(Some(valid_position_id));

    let database = SnapshotBlobTestDatabase {
        orders: AHashMap::from([(valid_order_id, order)]),
        order_positions: AHashMap::from([
            (valid_order_id, valid_position_id),
            (stale_order_id, stale_position_id),
        ]),
        ..Default::default()
    };

    let mut cache = Cache::new(None, Some(Box::new(database)));

    futures::executor::block_on(cache.cache_all()).expect("cache all");

    assert_eq!(cache.position_id(&valid_order_id), Some(&valid_position_id));
    assert_eq!(cache.position_id(&stale_order_id), None);
    cache.build_index();
    assert_eq!(cache.position_id(&stale_order_id), None);
    assert!(cache.check_integrity());

    futures::executor::block_on(cache.cache_all()).expect("cache all again");
    assert_eq!(cache.position_id(&valid_order_id), Some(&valid_position_id));
    assert_eq!(cache.position_id(&stale_order_id), None);
}

#[rstest]
fn test_cache_orders_filters_legacy_order_position_without_backing_order(audusd_sim: CurrencyPair) {
    let valid_order_id = ClientOrderId::from("O-VALID");
    let stale_order_id = ClientOrderId::from("SPREAD-LEG-STALE");
    let valid_position_id = PositionId::from("P-VALID");
    let stale_position_id = PositionId::from("P-STALE");
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(valid_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    order.set_position_id(Some(valid_position_id));

    let database = SnapshotBlobTestDatabase {
        orders: AHashMap::from([(valid_order_id, order)]),
        order_positions: AHashMap::from([
            (valid_order_id, valid_position_id),
            (stale_order_id, stale_position_id),
        ]),
        ..Default::default()
    };

    let mut cache = Cache::new(None, Some(Box::new(database)));

    futures::executor::block_on(cache.cache_orders()).expect("cache orders");

    assert_eq!(cache.position_id(&valid_order_id), Some(&valid_position_id));
    assert_eq!(cache.position_id(&stale_order_id), None);
    cache.build_index();
    assert_eq!(cache.position_id(&stale_order_id), None);
    assert!(cache.check_integrity());

    futures::executor::block_on(cache.cache_orders()).expect("cache orders again");
    assert_eq!(cache.position_id(&valid_order_id), Some(&valid_position_id));
    assert_eq!(cache.position_id(&stale_order_id), None);
}

#[rstest]
#[case::external_add_order(true, StrategyId::external(), StrategyId::external())]
#[case::external_add_position_id(false, StrategyId::external(), StrategyId::external())]
#[case::other_add_order(true, StrategyId::from("OTHER-001"), StrategyId::test_default())]
#[case::other_add_position_id(false, StrategyId::from("OTHER-001"), StrategyId::test_default())]
fn test_index_position_preserves_external_owner(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] index_with_order: bool,
    #[case] owner_strategy_id: StrategyId,
    #[case] expected_strategy_id: StrategyId,
) {
    let instrument: InstrumentAny = audusd_sim.into();
    let open_order = OrderTestBuilder::new(OrderType::Market)
        .strategy_id(owner_strategy_id)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("POSITION-OPEN"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &open_order,
        &instrument,
        Some(TradeId::new("T-OPEN")),
        Some(PositionId::new("P-EXISTING")),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());
    cache.add_position(&position, OmsType::Netting).unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("STRATEGY-REDUCE"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(25_000))
        .reduce_only(true)
        .build();

    cache
        .add_order(
            order.clone(),
            index_with_order.then_some(position.id),
            None,
            false,
        )
        .unwrap();

    if !index_with_order {
        cache
            .add_position_id(
                &position.id,
                &instrument.id().venue,
                &order.client_order_id(),
                &order.strategy_id(),
            )
            .unwrap();
    }

    assert_eq!(
        cache.position_id(&order.client_order_id()),
        Some(&position.id)
    );
    assert_eq!(
        cache.strategy_id_for_position(&position.id),
        Some(&expected_strategy_id)
    );
    assert_eq!(
        cache.position_ids(None, None, Some(&owner_strategy_id), None),
        AHashSet::from_iter([position.id])
    );
    assert_eq!(
        cache.position_ids(None, None, Some(&order.strategy_id()), None),
        if expected_strategy_id == order.strategy_id() {
            AHashSet::from_iter([position.id])
        } else {
            AHashSet::new()
        }
    );
    assert_eq!(
        serde_json::to_value(&*cache.position(&position.id).unwrap()).unwrap(),
        serde_json::to_value(&position).unwrap()
    );
}

#[rstest]
fn test_assign_position_ids_to_contingencies_propagates_parent_to_children(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let position_id = PositionId::new("P-1");
    let parent_id = ClientOrderId::from("PARENT-1");
    let child_a_id = ClientOrderId::from("CHILD-A");
    let child_b_id = ClientOrderId::from("CHILD-B");

    let mut parent = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .client_order_id(parent_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_a_id, child_b_id])
        .build();
    parent.set_position_id(Some(position_id));
    let parent_strategy_id = parent.strategy_id();
    cache.add_order(parent, None, None, false).unwrap();

    let child_a = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Sell)
        .price(Price::from("1.10000"))
        .quantity(Quantity::from(100_000))
        .client_order_id(child_a_id)
        .build();
    cache.add_order(child_a, None, None, false).unwrap();

    let child_b = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Sell)
        .price(Price::from("0.90000"))
        .quantity(Quantity::from(100_000))
        .client_order_id(child_b_id)
        .build();
    cache.add_order(child_b, None, None, false).unwrap();

    cache.assign_position_ids_to_contingencies();

    assert_eq!(
        cache.order(&child_a_id).unwrap().position_id(),
        Some(position_id),
    );
    assert_eq!(
        cache.order(&child_b_id).unwrap().position_id(),
        Some(position_id),
    );
    assert_eq!(cache.position_id(&child_a_id), Some(&position_id));
    assert_eq!(cache.position_id(&child_b_id), Some(&position_id));
    assert_eq!(
        cache.strategy_id_for_position(&position_id),
        Some(&parent_strategy_id),
    );

    let position_order_ids: AHashSet<ClientOrderId> = cache
        .orders_for_position(&position_id)
        .iter()
        .map(|o| o.client_order_id())
        .collect();
    assert!(position_order_ids.contains(&child_a_id));
    assert!(position_order_ids.contains(&child_b_id));
}

#[rstest]
fn test_assign_position_ids_to_contingencies_skips_non_oto_parent(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let position_id = PositionId::new("P-1");
    let parent_id = ClientOrderId::from("PARENT-1");
    let child_id = ClientOrderId::from("CHILD-1");

    let mut parent = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .client_order_id(parent_id)
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![child_id])
        .build();
    parent.set_position_id(Some(position_id));
    cache.add_order(parent, None, None, false).unwrap();

    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Sell)
        .price(Price::from("1.10000"))
        .quantity(Quantity::from(100_000))
        .client_order_id(child_id)
        .build();
    cache.add_order(child, None, None, false).unwrap();

    cache.assign_position_ids_to_contingencies();

    assert_eq!(cache.order(&child_id).unwrap().position_id(), None);
    assert_eq!(cache.position_id(&child_id), None);
}

#[rstest]
fn test_assign_position_ids_to_contingencies_skips_when_parent_has_no_position_id(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let parent_id = ClientOrderId::from("PARENT-1");
    let child_id = ClientOrderId::from("CHILD-1");

    let parent = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .client_order_id(parent_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .build();
    cache.add_order(parent, None, None, false).unwrap();

    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Sell)
        .price(Price::from("1.10000"))
        .quantity(Quantity::from(100_000))
        .client_order_id(child_id)
        .build();
    cache.add_order(child, None, None, false).unwrap();

    cache.assign_position_ids_to_contingencies();

    assert_eq!(cache.order(&child_id).unwrap().position_id(), None);
    assert_eq!(cache.position_id(&child_id), None);
}

#[rstest]
fn test_assign_position_ids_to_contingencies_does_not_overwrite_existing_child_position_id(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[values(false, true)] indexed_only: bool,
) {
    let parent_position_id = PositionId::new("P-PARENT");
    let child_position_id = PositionId::new("P-CHILD");
    let parent_id = ClientOrderId::from("PARENT-1");
    let child_id = ClientOrderId::from("CHILD-1");

    let mut parent = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .client_order_id(parent_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .build();
    parent.set_position_id(Some(parent_position_id));
    cache.add_order(parent, None, None, false).unwrap();

    let mut child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Sell)
        .price(Price::from("1.10000"))
        .quantity(Quantity::from(100_000))
        .client_order_id(child_id)
        .build();

    if !indexed_only {
        child.set_position_id(Some(child_position_id));
    }

    cache
        .add_order(
            child,
            indexed_only.then_some(child_position_id),
            None,
            false,
        )
        .unwrap();

    cache.assign_position_ids_to_contingencies();

    assert_eq!(
        cache.order(&child_id).unwrap().position_id(),
        (!indexed_only).then_some(child_position_id),
    );
    assert_eq!(
        cache.position_id(&child_id),
        indexed_only.then_some(&child_position_id)
    );
}

#[rstest]
fn test_assign_position_ids_to_contingencies_handles_missing_child(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let position_id = PositionId::new("P-1");
    let parent_id = ClientOrderId::from("PARENT-1");
    let absent_child_id = ClientOrderId::from("CHILD-ABSENT");

    let mut parent = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .client_order_id(parent_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![absent_child_id])
        .build();
    parent.set_position_id(Some(position_id));
    cache.add_order(parent, None, None, false).unwrap();

    cache.assign_position_ids_to_contingencies();

    assert_eq!(cache.position_id(&absent_child_id), None);
}

#[rstest]
fn test_assign_position_ids_to_contingencies_is_idempotent(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let position_id = PositionId::new("P-1");
    let parent_id = ClientOrderId::from("PARENT-1");
    let child_id = ClientOrderId::from("CHILD-1");

    let mut parent = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .client_order_id(parent_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .build();
    parent.set_position_id(Some(position_id));
    cache.add_order(parent, None, None, false).unwrap();

    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Sell)
        .price(Price::from("1.10000"))
        .quantity(Quantity::from(100_000))
        .client_order_id(child_id)
        .build();
    cache.add_order(child, None, None, false).unwrap();

    cache.assign_position_ids_to_contingencies();
    cache.assign_position_ids_to_contingencies();

    assert_eq!(
        cache.order(&child_id).unwrap().position_id(),
        Some(position_id),
    );
    assert_eq!(cache.position_id(&child_id), Some(&position_id));
    assert_eq!(cache.orders_for_position(&position_id).len(), 1);
}

#[rstest]
fn test_order_when_empty(cache: Cache) {
    let client_order_id = ClientOrderId::test_default();
    let result = cache.order(&client_order_id);
    assert!(result.is_none());
}

#[rstest]
fn test_try_order_when_empty(cache: Cache) {
    let client_order_id = ClientOrderId::test_default();
    let err = cache.try_order(&client_order_id).unwrap_err();

    assert_eq!(err, OrderLookupError::not_found(client_order_id));
    assert_eq!(
        err.to_string(),
        format!("{ORDER_NOT_FOUND}: {client_order_id}")
    );
}

#[rstest]
fn test_order_when_initialized(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    let client_order_id = order.client_order_id();
    cache.add_order(order, None, None, false).unwrap();

    let order_ref = cache.order(&client_order_id).unwrap();
    let order = order_ref.clone();
    drop(order_ref);
    assert_orders_eq(&cache.orders(None, None, None, None, None), &[&order]);
    assert!(cache.orders_open(None, None, None, None, None).is_empty());
    assert!(cache.orders_closed(None, None, None, None, None).is_empty());
    assert_orders_eq(
        &cache.orders_active_local(None, None, None, None, None),
        &[&order],
    );
    assert!(
        cache
            .orders_emulated(None, None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .orders_inflight(None, None, None, None, None)
            .is_empty()
    );
    assert!(cache.order_exists(&order.client_order_id()));
    assert!(!cache.is_order_open(&order.client_order_id()));
    assert!(!cache.is_order_closed(&order.client_order_id()));
    assert!(cache.is_order_active_local(&order.client_order_id()));
    assert!(!cache.is_order_emulated(&order.client_order_id()));
    assert!(!cache.is_order_inflight(&order.client_order_id()));
    assert!(!cache.is_order_pending_cancel_local(&order.client_order_id()));
    assert_eq!(cache.orders_open_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_closed_count(None, None, None, None, None), 0);
    assert_eq!(
        cache.orders_active_local_count(None, None, None, None, None),
        1
    );
    assert_eq!(cache.orders_emulated_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_inflight_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);
    assert_eq!(cache.venue_order_id(&order.client_order_id()), None);
}

#[rstest]
fn test_try_order_when_initialized(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let result = cache.try_order(&client_order_id).unwrap();

    assert_eq!(result, order);
}

#[rstest]
fn test_order_when_submitted(mut cache: Cache, audusd_sim: CurrencyPair) {
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    update_order_with_event(&mut cache, &mut order, submitted);

    // check the status change of the cached order
    let cached_order = cache.order(&client_order_id).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Submitted);

    let result = cache.order(&order.client_order_id()).unwrap();

    assert_eq!(order.status(), OrderStatus::Submitted);
    assert_eq!(&*result, &order);
    drop(result);
    assert_orders_eq(&cache.orders(None, None, None, None, None), &[&order]);
    assert!(cache.orders_open(None, None, None, None, None).is_empty());
    assert!(cache.orders_closed(None, None, None, None, None).is_empty());
    assert!(
        cache
            .orders_active_local(None, None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .orders_emulated(None, None, None, None, None)
            .is_empty()
    );
    assert!(
        !cache
            .orders_inflight(None, None, None, None, None)
            .is_empty()
    );
    assert!(cache.order_exists(&order.client_order_id()));
    assert!(!cache.is_order_open(&order.client_order_id()));
    assert!(!cache.is_order_closed(&order.client_order_id()));
    assert!(!cache.is_order_active_local(&order.client_order_id()));
    assert!(!cache.is_order_emulated(&order.client_order_id()));
    assert!(cache.is_order_inflight(&order.client_order_id()));
    assert!(!cache.is_order_pending_cancel_local(&order.client_order_id()));
    assert_eq!(cache.orders_open_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_closed_count(None, None, None, None, None), 0);
    assert_eq!(
        cache.orders_active_local_count(None, None, None, None, None),
        0
    );
    assert_eq!(cache.orders_emulated_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_inflight_count(None, None, None, None, None), 1);
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);
    assert_eq!(cache.venue_order_id(&order.client_order_id()), None);
}

#[rstest]
fn test_update_order_applies_event_to_cached_order(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    let client_order_id = order.client_order_id();
    cache.add_order(order, None, None, false).unwrap();

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    let applied = cache.update_order(&submitted).unwrap();
    let cached_order = cache.order(&client_order_id).unwrap();

    assert_eq!(applied.status(), OrderStatus::Submitted);
    assert_eq!(cached_order.status(), OrderStatus::Submitted);
    assert!(
        cache
            .orders_active_local(None, None, None, None, None)
            .is_empty()
    );
    assert_eq!(cache.orders_inflight(None, None, None, None, None).len(), 1);
    assert!(cache.is_order_inflight(&client_order_id));
}

#[rstest]
fn test_update_order_returns_not_found_for_missing_order(mut cache: Cache) {
    let event = OrderEventAny::Submitted(OrderSubmitted::default());
    let client_order_id = event.client_order_id();

    let err = cache.update_order(&event).unwrap_err();
    match err.downcast_ref::<OrderError>() {
        Some(OrderError::NotFound(id)) => assert_eq!(*id, client_order_id),
        other => panic!("Expected OrderError::NotFound, was {other:?}"),
    }
}

#[rstest]
fn test_add_venue_order_id_rejects_cross_order_claim_and_retains_historical_alias(
    mut cache: Cache,
) {
    let client_order_id1 = ClientOrderId::new("O-1");
    let client_order_id2 = ClientOrderId::new("O-2");
    let venue_order_id1 = VenueOrderId::new("V-1");
    let venue_order_id2 = VenueOrderId::new("V-2");

    cache
        .add_venue_order_id(&client_order_id1, &venue_order_id1, false)
        .unwrap();
    cache
        .add_venue_order_id(&client_order_id1, &venue_order_id2, true)
        .unwrap();

    let client_order_ids = cache.index.client_order_ids.clone();
    let venue_order_ids = cache.index.venue_order_ids.clone();
    let error = cache
        .add_venue_order_id(&client_order_id2, &venue_order_id2, false)
        .unwrap_err();

    assert_eq!(
        error.downcast_ref::<VenueOrderIdOwnershipError>(),
        Some(&VenueOrderIdOwnershipError {
            venue_order_id: venue_order_id2,
            existing_client_order_id: client_order_id1,
            claimant_client_order_id: client_order_id2,
        })
    );
    let message = error.to_string();
    assert!(message.contains("V-2"));
    assert!(message.contains("O-1"));
    assert!(message.contains("O-2"));
    assert_eq!(cache.index.client_order_ids, client_order_ids);
    assert_eq!(cache.index.venue_order_ids, venue_order_ids);
    assert_eq!(
        cache.client_order_id(&venue_order_id1),
        Some(&client_order_id1)
    );
    assert_eq!(
        cache.client_order_id(&venue_order_id2),
        Some(&client_order_id1)
    );
    assert_eq!(
        cache.venue_order_id(&client_order_id1),
        Some(&venue_order_id2)
    );
    assert_eq!(cache.venue_order_id(&client_order_id2), None);
}

#[rstest]
fn test_index_venue_order_id_establishes_forward_mapping_when_unmapped(mut cache: Cache) {
    let client_order_id = ClientOrderId::new("O-1");
    let venue_order_id = VenueOrderId::new("V-1");

    cache
        .index_venue_order_id(&client_order_id, &venue_order_id)
        .unwrap();

    assert_eq!(
        cache.venue_order_id(&client_order_id),
        Some(&venue_order_id)
    );
    assert_eq!(
        cache.client_order_id(&venue_order_id),
        Some(&client_order_id)
    );
}

#[rstest]
fn test_index_venue_order_id_registers_superseded_generation_without_moving_current_mapping(
    mut cache: Cache,
) {
    let client_order_id = ClientOrderId::new("O-1");
    let superseded_venue_order_id = VenueOrderId::new("V-SUPERSEDED");
    let current_venue_order_id = VenueOrderId::new("V-CURRENT");

    cache
        .add_venue_order_id(&client_order_id, &superseded_venue_order_id, false)
        .unwrap();
    cache
        .add_venue_order_id(&client_order_id, &current_venue_order_id, true)
        .unwrap();

    // Mass status re-registers the superseded generation of a replaced order.
    cache
        .index_venue_order_id(&client_order_id, &superseded_venue_order_id)
        .unwrap();

    assert_eq!(
        cache.venue_order_id(&client_order_id),
        Some(&current_venue_order_id)
    );
    assert_eq!(
        cache.client_order_id(&superseded_venue_order_id),
        Some(&client_order_id)
    );
    assert_eq!(
        cache.client_order_id(&current_venue_order_id),
        Some(&client_order_id)
    );
}

#[rstest]
fn test_index_venue_order_id_rejects_cross_order_claim(mut cache: Cache) {
    let client_order_id1 = ClientOrderId::new("O-1");
    let client_order_id2 = ClientOrderId::new("O-2");
    let venue_order_id1 = VenueOrderId::new("V-1");
    let venue_order_id2 = VenueOrderId::new("V-2");

    cache
        .add_venue_order_id(&client_order_id1, &venue_order_id1, false)
        .unwrap();
    cache
        .add_venue_order_id(&client_order_id1, &venue_order_id2, true)
        .unwrap();

    let error = cache
        .index_venue_order_id(&client_order_id2, &venue_order_id2)
        .unwrap_err();

    assert_eq!(
        error.downcast_ref::<VenueOrderIdOwnershipError>(),
        Some(&VenueOrderIdOwnershipError {
            venue_order_id: venue_order_id2,
            existing_client_order_id: client_order_id1,
            claimant_client_order_id: client_order_id2,
        })
    );
    assert_eq!(
        cache.venue_order_id(&client_order_id1),
        Some(&venue_order_id2)
    );
    assert_eq!(cache.venue_order_id(&client_order_id2), None);
    assert_eq!(
        cache.client_order_id(&venue_order_id2),
        Some(&client_order_id1)
    );
}

#[rstest]
fn test_update_order_rejects_cross_order_venue_id_claim_atomically(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let venue_order_id = VenueOrderId::new("V-SHARED");
    let owner_id = ClientOrderId::new("O-OWNER");
    cache
        .add_venue_order_id(&owner_id, &venue_order_id, false)
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(ClientOrderId::new("O-CLAIMANT"))
        .instrument_id(audusd_sim.id())
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, AccountId::new("SIM-001"));
    let submitted_order = cache.update_order(&submitted).unwrap();
    let canonical_before = cache
        .order(&submitted_order.client_order_id())
        .unwrap()
        .clone();
    let accepted =
        TestOrderEventStubs::accepted(&submitted_order, AccountId::new("SIM-001"), venue_order_id);

    let error = cache.update_order(&accepted).unwrap_err();

    assert!(error.to_string().contains("already owned"));
    assert_eq!(
        cache
            .order(&submitted_order.client_order_id())
            .unwrap()
            .clone(),
        canonical_before
    );
    assert_eq!(cache.client_order_id(&venue_order_id), Some(&owner_id));
    assert_eq!(
        cache.venue_order_id(&submitted_order.client_order_id()),
        None
    );
}

#[rstest]
fn test_update_order_rejects_invalid_transition_without_mutating(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order, None, None, false).unwrap();

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    cache.update_order(&submitted).unwrap();
    let event_count = cache.order(&client_order_id).unwrap().event_count();

    let err = cache.update_order(&submitted).unwrap_err();
    let cached_order = cache.order(&client_order_id).unwrap();

    assert!(matches!(
        err.downcast_ref::<OrderError>(),
        Some(OrderError::InvalidStateTransition)
    ));
    assert_eq!(cached_order.status(), OrderStatus::Submitted);
    assert_eq!(
        cached_order.previous_status(),
        Some(OrderStatus::Initialized)
    );
    assert_eq!(cached_order.event_count(), event_count);
    assert!(cache.is_order_inflight(&client_order_id));
}

#[rstest]
fn test_order_mut_returns_none_for_missing_order(mut cache: Cache) {
    let client_order_id = ClientOrderId::from("O-MISSING");
    assert!(cache.order_mut(&client_order_id).is_none());
}

#[rstest]
fn test_try_order_owned_when_empty(cache: Cache) {
    let client_order_id = ClientOrderId::test_default();
    let err = cache.try_order_owned(&client_order_id).unwrap_err();

    assert_eq!(err, OrderLookupError::not_found(client_order_id));
    assert_eq!(
        err.to_string(),
        format!("{ORDER_NOT_FOUND}: {client_order_id}")
    );
}

#[rstest]
fn test_order_owned_returns_independent_snapshot(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order, None, None, false).unwrap();

    let snapshot = cache.order_owned(&client_order_id).unwrap();

    // Snapshot is independent: subsequent cache mutations do not affect it.
    cache
        .order_mut(&client_order_id)
        .unwrap()
        .set_position_id(Some(PositionId::from("P-001")));

    assert!(snapshot.position_id().is_none());
    assert_eq!(
        cache.order(&client_order_id).unwrap().position_id(),
        Some(PositionId::from("P-001"))
    );
}

#[rstest]
fn test_try_order_owned_returns_independent_snapshot(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order, None, None, false).unwrap();

    let snapshot = cache.try_order_owned(&client_order_id).unwrap();

    cache
        .order_mut(&client_order_id)
        .unwrap()
        .set_position_id(Some(PositionId::from("P-001")));

    assert!(snapshot.position_id().is_none());
    assert_eq!(
        cache.order(&client_order_id).unwrap().position_id(),
        Some(PositionId::from("P-001"))
    );
}

#[rstest]
fn test_order_mut_writes_propagate_to_subsequent_reads(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order, None, None, false).unwrap();

    cache
        .order_mut(&client_order_id)
        .unwrap()
        .set_position_id(Some(PositionId::from("P-001")));

    assert_eq!(
        cache.order(&client_order_id).unwrap().position_id(),
        Some(PositionId::from("P-001"))
    );
}

#[rstest]
fn test_add_order_indexes_accepted_snapshot(mut cache: Cache, audusd_sim: CurrencyPair) {
    let venue_order_id = VenueOrderId::new("V-INSERT-ACCEPTED");
    let account_id = AccountId::new("SIM-ACCEPTED");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .client_order_id(ClientOrderId::new("O-INSERT-ACCEPTED"))
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
    order.apply(accepted).unwrap();

    cache.add_order(order, None, None, false).unwrap();

    let assert_indexes = |cache: &Cache| {
        assert_eq!(
            cache.venue_order_id(&client_order_id),
            Some(&venue_order_id)
        );
        assert_eq!(
            cache.client_order_id(&venue_order_id),
            Some(&client_order_id)
        );
        assert_eq!(
            cache.client_order_ids_open(None, None, None, Some(&account_id)),
            AHashSet::from([client_order_id]),
        );
    };

    assert_indexes(&cache);
    cache.build_index();
    assert_indexes(&cache);
}

#[rstest]
fn test_add_order_rejects_conflicting_snapshot_venue_id_history(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let owner_id = ClientOrderId::new("O-OWNER");
    let claimant_id = ClientOrderId::new("O-CLAIMANT");
    let historical_id = VenueOrderId::new("V-OWNED");
    let current_id = VenueOrderId::new("V-CURRENT");
    let account_id = AccountId::new("SIM-001");
    cache
        .add_venue_order_id(&owner_id, &historical_id, false)
        .unwrap();
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .client_order_id(claimant_id)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, historical_id);
    order.apply(accepted).unwrap();
    let updated = build_order_updated(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        claimant_id,
        order.quantity(),
        Some(current_id),
        Some(account_id),
        order.price(),
        None,
        None,
    );
    order.apply(OrderEventAny::Updated(updated)).unwrap();

    let error = cache.add_order(order, None, None, false).unwrap_err();

    assert_eq!(
        error.downcast_ref::<VenueOrderIdOwnershipError>(),
        Some(&VenueOrderIdOwnershipError {
            venue_order_id: historical_id,
            existing_client_order_id: owner_id,
            claimant_client_order_id: claimant_id,
        }),
    );
    assert!(!cache.order_exists(&claimant_id));
    assert!(
        cache
            .client_order_ids_open(None, None, None, None)
            .is_empty()
    );
    assert_eq!(cache.venue_order_id(&claimant_id), None);
    assert_eq!(cache.client_order_id(&current_id), None);
    assert_eq!(cache.client_order_id(&historical_id), Some(&owner_id));
}

#[rstest]
fn test_add_order_replace_existing_overwrites_value(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();
    let original_cell = cache.orders.get(&client_order_id).unwrap().clone();
    cache.update_order_pending_cancel_local(&order);

    let mut replacement = order;
    replacement.set_position_id(Some(PositionId::from("P-NEW")));
    cache.add_order(replacement, None, None, true).unwrap();

    assert_eq!(
        original_cell.as_ptr(),
        cache.orders.get(&client_order_id).unwrap().as_ptr(),
    );
    assert_eq!(
        cache.order(&client_order_id).unwrap().position_id(),
        Some(PositionId::from("P-NEW"))
    );
    assert_eq!(
        cache.client_order_ids(None, Some(&audusd_sim.id), None, None),
        AHashSet::from([client_order_id]),
    );
    assert!(cache.is_order_pending_cancel_local(&client_order_id));
}

#[rstest]
fn test_add_order_replacement_removes_old_filters(mut cache: Cache, audusd_sim: CurrencyPair) {
    let old_instrument_id = audusd_sim.id;
    let new_instrument_id = InstrumentId::from("EUR/USD.OTHER");
    let old_strategy_id = StrategyId::from("S-OLD");
    let new_strategy_id = StrategyId::from("S-NEW");
    let old_account_id = AccountId::from("SIM-OLD");
    let new_account_id = AccountId::from("SIM-NEW");
    let old_exec_algorithm_id = ExecAlgorithmId::from("TWAP");
    let new_exec_algorithm_id = ExecAlgorithmId::from("VWAP");
    let old_spawn_id = ClientOrderId::from("O-SPAWN-OLD");
    let new_spawn_id = ClientOrderId::from("O-SPAWN-NEW");
    let client_order_id = ClientOrderId::from("O-REPLACED");
    let mut old_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(old_instrument_id)
        .strategy_id(old_strategy_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .exec_algorithm_id(old_exec_algorithm_id)
        .exec_spawn_id(old_spawn_id)
        .build();
    cache
        .add_order(old_order.clone(), None, None, false)
        .unwrap();
    promote_to_open(
        &mut cache,
        &mut old_order,
        old_account_id,
        VenueOrderId::from("V-OLD"),
    );

    let mut replacement = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(new_instrument_id)
        .strategy_id(new_strategy_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .price(Price::from("2.00000"))
        .quantity(Quantity::from(200_000))
        .exec_algorithm_id(new_exec_algorithm_id)
        .exec_spawn_id(new_spawn_id)
        .build();
    replacement
        .apply(TestOrderEventStubs::submitted(&replacement, new_account_id))
        .unwrap();
    cache.add_order(replacement, None, None, true).unwrap();

    assert!(
        cache
            .orders(Some(&old_instrument_id.venue), None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .orders(None, Some(&old_instrument_id), None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .orders(None, None, Some(&old_strategy_id), None, None)
            .is_empty()
    );
    assert!(
        cache
            .orders(None, None, None, Some(&old_account_id), None)
            .is_empty()
    );
    assert!(
        cache
            .orders_for_exec_algorithm(&old_exec_algorithm_id, None, None, None, None, None)
            .is_empty()
    );
    assert!(cache.orders_for_exec_spawn(&old_spawn_id).is_empty());
    assert!(cache.orders_open(None, None, None, None, None).is_empty());
    assert_eq!(cache.venue_order_id(&client_order_id), None);
    assert_eq!(
        cache.client_order_id(&VenueOrderId::from("V-OLD")),
        Some(&client_order_id),
    );
    assert_eq!(
        cache.client_order_ids(
            Some(&new_instrument_id.venue),
            Some(&new_instrument_id),
            Some(&new_strategy_id),
            Some(&new_account_id),
        ),
        AHashSet::from([client_order_id]),
    );
    assert_eq!(
        cache
            .orders_for_exec_algorithm(&new_exec_algorithm_id, None, None, None, None, None)
            .len(),
        1,
    );
    assert_eq!(cache.orders_for_exec_spawn(&new_spawn_id).len(), 1);
    assert_eq!(
        cache.client_order_ids_inflight(None, None, None, None),
        AHashSet::from([client_order_id])
    );
    assert!(cache.check_integrity());
}

#[rstest]
fn test_add_order_replacement_moves_position_and_client_mappings(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let client_order_id = ClientOrderId::from("O-REPLACED-MAPPINGS");
    let old_position_id = PositionId::from("P-OLD");
    let new_position_id = PositionId::from("P-NEW");
    let old_client_id = ClientId::from("CLIENT-OLD");
    let new_client_id = ClientId::from("CLIENT-NEW");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    cache
        .add_order(
            order.clone(),
            Some(old_position_id),
            Some(old_client_id),
            false,
        )
        .unwrap();

    cache
        .add_order(
            order.clone(),
            Some(new_position_id),
            Some(new_client_id),
            true,
        )
        .unwrap();
    cache.add_order(order, None, None, true).unwrap();

    assert_eq!(cache.position_id(&client_order_id), Some(&new_position_id));
    assert!(cache.orders_for_position(&old_position_id).is_empty());
    assert!(!cache.index.position_orders.contains_key(&old_position_id));
    assert!(!cache.index.position_strategy.contains_key(&old_position_id));
    assert_eq!(cache.orders_for_position(&new_position_id).len(), 1);
    assert_eq!(cache.client_id(&client_order_id), Some(&new_client_id));
}

#[rstest]
fn test_add_order_replacement_removes_unbacked_position_and_strategy(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let client_order_id = ClientOrderId::from("O-REPLACED-STRATEGY");
    let old_strategy_id = StrategyId::from("S-OLD");
    let new_strategy_id = StrategyId::from("S-NEW");
    let old_position_id = PositionId::from("P-OLD");
    let new_position_id = PositionId::from("P-NEW");
    let old_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .strategy_id(old_strategy_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    cache
        .add_order(old_order, Some(old_position_id), None, false)
        .unwrap();
    let replacement = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .strategy_id(new_strategy_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(200_000))
        .build();

    cache
        .add_order(replacement, Some(new_position_id), None, true)
        .unwrap();

    assert!(!cache.strategy_ids().contains(&old_strategy_id));
    assert!(!cache.index.strategy_orders.contains_key(&old_strategy_id));
    assert!(
        !cache
            .index
            .strategy_positions
            .contains_key(&old_strategy_id)
    );
    assert!(!cache.index.position_strategy.contains_key(&old_position_id));
    assert_eq!(cache.position_id(&client_order_id), Some(&new_position_id));
    assert!(cache.strategy_ids().contains(&new_strategy_id));
}

#[rstest]
fn test_add_order_replacement_rejects_venue_id_conflict_before_commit(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let client_order_id = ClientOrderId::from("O-REPLACE-CONFLICT");
    let new_instrument_id = InstrumentId::from("EUR/USD.OTHER");
    let venue_order_id = VenueOrderId::from("V-OWNED");
    let owner_id = ClientOrderId::from("O-OWNER");
    let old_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    cache
        .add_order(old_order.clone(), None, None, false)
        .unwrap();
    cache
        .add_venue_order_id(&owner_id, &venue_order_id, false)
        .unwrap();

    let mut replacement = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(new_instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .price(Price::from("2.00000"))
        .quantity(Quantity::from(200_000))
        .build();
    let account_id = AccountId::from("SIM-NEW");
    replacement
        .apply(TestOrderEventStubs::submitted(&replacement, account_id))
        .unwrap();
    replacement
        .apply(OrderEventAny::Filled(build_order_filled(
            replacement.trader_id(),
            replacement.strategy_id(),
            replacement.instrument_id(),
            client_order_id,
            venue_order_id,
            account_id,
            TradeId::from("T-CONFLICT"),
            replacement.order_side(),
            replacement.order_type(),
            Quantity::from(1),
            Price::from("2.00000"),
            Currency::USD(),
            LiquiditySide::Maker,
            None,
            None,
        )))
        .unwrap();
    assert!(replacement.venue_order_ids().is_empty());

    let error = cache.add_order(replacement, None, None, true).unwrap_err();

    assert!(error.is::<VenueOrderIdOwnershipError>());
    assert_eq!(
        cache.order(&client_order_id).unwrap().instrument_id(),
        audusd_sim.id
    );
    assert_eq!(
        cache
            .orders(None, Some(&audusd_sim.id), None, None, None)
            .len(),
        1,
    );
    assert!(
        cache
            .orders(None, Some(&new_instrument_id), None, None, None)
            .is_empty()
    );
    assert_eq!(cache.client_order_id(&venue_order_id), Some(&owner_id));
    assert_eq!(
        cache.order(&client_order_id).unwrap().status(),
        old_order.status()
    );
}

#[rstest]
fn test_add_order_replacement_indexes_new_venue_order_id(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let client_order_id = ClientOrderId::from("O-REPLACE-VENUE-ID");
    let venue_order_id = VenueOrderId::from("V-NEW");
    let account_id = AccountId::from("SIM-NEW");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    cache.add_order(order.clone(), None, None, false).unwrap();
    let mut replacement = order;
    replacement
        .apply(TestOrderEventStubs::submitted(&replacement, account_id))
        .unwrap();
    replacement
        .apply(OrderEventAny::Filled(build_order_filled(
            replacement.trader_id(),
            replacement.strategy_id(),
            replacement.instrument_id(),
            client_order_id,
            venue_order_id,
            account_id,
            TradeId::from("T-NEW"),
            replacement.order_side(),
            replacement.order_type(),
            Quantity::from(1),
            Price::from("1.00000"),
            Currency::USD(),
            LiquiditySide::Maker,
            None,
            None,
        )))
        .unwrap();
    assert!(replacement.venue_order_ids().is_empty());

    cache.add_order(replacement, None, None, true).unwrap();

    assert_eq!(
        cache.venue_order_id(&client_order_id),
        Some(&venue_order_id)
    );
    assert_eq!(
        cache.client_order_id(&venue_order_id),
        Some(&client_order_id)
    );
    assert_eq!(
        cache.client_order_ids_open(None, None, None, None),
        AHashSet::from([client_order_id]),
    );
}

#[rstest]
fn test_add_order_replacement_preserves_other_orders_in_old_buckets(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let old_instrument_id = audusd_sim.id;
    let new_instrument_id = InstrumentId::from("EUR/USD.OTHER");
    let old_strategy_id = StrategyId::from("S-OLD");
    let new_strategy_id = StrategyId::from("S-NEW");
    let old_exec_algorithm_id = ExecAlgorithmId::from("TWAP");
    let old_spawn_id = ClientOrderId::from("O-SPAWN-OLD");
    let old_position_id = PositionId::from("P-OLD");
    let new_position_id = PositionId::from("P-NEW");
    let client_order_id = ClientOrderId::from("O-REPLACED");
    let sibling_id = ClientOrderId::from("O-SIBLING");
    for order_id in [client_order_id, sibling_id] {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(old_instrument_id)
            .strategy_id(old_strategy_id)
            .client_order_id(order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100_000))
            .exec_algorithm_id(old_exec_algorithm_id)
            .exec_spawn_id(old_spawn_id)
            .build();
        cache
            .add_order(order, Some(old_position_id), None, false)
            .unwrap();
    }

    let replacement = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(new_instrument_id)
        .strategy_id(new_strategy_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(200_000))
        .build();
    cache
        .add_order(replacement, Some(new_position_id), None, true)
        .unwrap();

    assert_eq!(
        cache.client_order_ids(
            Some(&old_instrument_id.venue),
            Some(&old_instrument_id),
            Some(&old_strategy_id),
            None,
        ),
        AHashSet::from([sibling_id]),
    );
    assert_eq!(
        cache
            .orders_for_exec_algorithm(&old_exec_algorithm_id, None, None, None, None, None)
            .iter()
            .map(|order| order.client_order_id())
            .collect::<AHashSet<_>>(),
        AHashSet::from([sibling_id]),
    );
    assert_eq!(
        cache
            .orders_for_exec_spawn(&old_spawn_id)
            .iter()
            .map(|order| order.client_order_id())
            .collect::<AHashSet<_>>(),
        AHashSet::from([sibling_id]),
    );
    assert_eq!(
        cache
            .orders_for_position(&old_position_id)
            .iter()
            .map(|order| order.client_order_id())
            .collect::<AHashSet<_>>(),
        AHashSet::from([sibling_id]),
    );
    assert_eq!(cache.position_id(&client_order_id), Some(&new_position_id));
}

#[rstest]
fn test_add_order_replacement_clears_closed_lifecycle(mut cache: Cache, audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let old_order = closed_order_in_cache(&mut cache, &instrument, "O-REPLACE-CLOSED");
    let client_order_id = old_order.client_order_id();
    let replacement = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(200_000))
        .build();

    cache.add_order(replacement, None, None, true).unwrap();

    assert!(cache.orders_closed(None, None, None, None, None).is_empty());
    assert!(cache.orders_open(None, None, None, None, None).is_empty());
    assert_eq!(
        cache.client_order_ids_active_local(None, None, None, None),
        AHashSet::from([client_order_id]),
    );
}

#[rstest]
fn test_add_order_replacement_clears_pending_cancel_when_closed(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let account_id = AccountId::from("SIM-001");
    let venue_order_id = VenueOrderId::from("V-PENDING-CANCEL");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();
    promote_to_open(&mut cache, &mut order, account_id, venue_order_id);
    cache.update_order_pending_cancel_local(&order);
    order
        .apply(OrderEventAny::Canceled(build_order_canceled(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            client_order_id,
            Some(venue_order_id),
            Some(account_id),
        )))
        .unwrap();

    cache.add_order(order, None, None, true).unwrap();

    assert!(!cache.is_order_pending_cancel_local(&client_order_id));
    assert_eq!(
        cache.client_order_ids_closed(None, None, None, None),
        AHashSet::from([client_order_id]),
    );
    assert!(
        cache
            .client_order_ids_open(None, None, None, None)
            .is_empty()
    );
}

#[rstest]
fn test_replace_order_overwrites_value(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let mut replacement = order;
    replacement.set_position_id(Some(PositionId::from("P-REPLACED")));
    cache.replace_order(&replacement).unwrap();

    assert_eq!(
        cache.order(&client_order_id).unwrap().position_id(),
        Some(PositionId::from("P-REPLACED"))
    );
}

#[rstest]
fn test_replace_order_cleans_up_orphaned_source_position(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let old_position_id = PositionId::new("P-UNCACHED");
    let destination = snapshot_test_position();
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(ClientOrderId::new("O-MOVED"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache
        .add_order(order.clone(), Some(old_position_id), None, false)
        .unwrap();
    cache
        .add_position_without_order(&destination, OmsType::Netting)
        .unwrap();

    order.set_position_id(Some(destination.id));
    cache.replace_order(&order).unwrap();

    assert_eq!(cache.position_id(&client_order_id), Some(&destination.id));
    assert_eq!(
        order_id_set(&cache.orders_for_position(&destination.id)),
        AHashSet::from([client_order_id]),
    );
    assert!(cache.orders_for_position(&old_position_id).is_empty());
    assert!(cache.check_integrity());
}

#[rstest]
#[case::linked_only(false)]
#[case::backed_by_fill(true)]
fn test_replace_order_moves_position_indexes(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] backed_by_fill: bool,
) {
    let old_position = snapshot_test_position();
    let old_position_id = old_position.id;
    let new_position_id = PositionId::new("P-DESTINATION");
    let instrument = InstrumentAny::CurrencyPair(audusd_sim.clone());
    let destination_strategy_id = StrategyId::new("DESTINATION-001");
    let mut destination_fill = old_position.events[0].clone();
    destination_fill.position_id = Some(new_position_id);
    destination_fill.client_order_id = ClientOrderId::new("O-DESTINATION-ENTRY");
    destination_fill.trade_id = TradeId::new("T-DESTINATION-ENTRY");
    destination_fill.strategy_id = destination_strategy_id;
    let new_position = Position::new(&instrument, destination_fill);

    let client_order_id = if backed_by_fill {
        old_position.opening_order_id
    } else {
        ClientOrderId::new("O-MOVED")
    };

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(client_order_id)
        .quantity(Quantity::from(100_000))
        .build();
    order.set_position_id(Some(old_position_id));
    cache
        .add_order(order.clone(), Some(old_position_id), None, false)
        .unwrap();
    cache
        .add_position_without_order(&old_position, OmsType::Netting)
        .unwrap();
    cache
        .add_position_without_order(&new_position, OmsType::Netting)
        .unwrap();

    order.set_position_id(Some(new_position_id));
    cache.replace_order(&order).unwrap();

    let expected_old_orders: AHashSet<_> = backed_by_fill
        .then_some(client_order_id)
        .into_iter()
        .collect();
    let order_strategy_id = order.strategy_id();

    let assert_indexes = |cache: &Cache| {
        assert_eq!(cache.position_id(&client_order_id), Some(&new_position_id));
        assert_eq!(
            cache
                .position_for_order(&client_order_id)
                .map(|position| position.id),
            Some(new_position_id),
        );
        assert_eq!(
            order_id_set(&cache.orders_for_position(&old_position_id)),
            expected_old_orders,
        );
        assert_eq!(
            order_id_set(&cache.orders_for_position(&new_position_id)),
            AHashSet::from([client_order_id]),
        );
        assert_eq!(
            cache.strategy_id_for_position(&new_position_id),
            Some(&destination_strategy_id),
        );
        assert_eq!(
            cache.position_ids(None, None, Some(&order_strategy_id), None),
            AHashSet::from([old_position_id]),
        );
    };

    assert_indexes(&cache);
    cache.build_index();
    assert_indexes(&cache);
}

#[rstest]
#[case::unset(None)]
#[case::unchanged(Some(PositionId::new("P-SNAPSHOT")))]
fn test_replace_order_preserves_independently_indexed_position(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] snapshot_position_id: Option<PositionId>,
) {
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .quantity(Quantity::from(100_000))
        .build();
    order.set_position_id(snapshot_position_id);
    let client_order_id = order.client_order_id();
    let indexed_position_id = PositionId::new("P-INDEXED");
    cache
        .add_order(order.clone(), Some(indexed_position_id), None, false)
        .unwrap();

    cache.replace_order(&order).unwrap();

    assert_eq!(
        cache.position_id(&client_order_id),
        Some(&indexed_position_id),
    );
    assert_eq!(
        order_id_set(&cache.orders_for_position(&indexed_position_id)),
        AHashSet::from([client_order_id]),
    );
}

#[rstest]
fn test_replace_order_rejects_reverse_venue_id_conflict_before_commit(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .client_order_id(ClientOrderId::new("O-CLAIMANT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();
    let owner_id = ClientOrderId::new("O-OWNER");
    let venue_order_id = VenueOrderId::new("V-OWNED");
    cache
        .add_venue_order_id(&owner_id, &venue_order_id, false)
        .unwrap();
    let mut replacement = order.clone();
    let submitted = TestOrderEventStubs::submitted(&replacement, AccountId::new("SIM-001"));
    replacement.apply(submitted).unwrap();
    let accepted =
        TestOrderEventStubs::accepted(&replacement, AccountId::new("SIM-001"), venue_order_id);
    replacement.apply(accepted).unwrap();

    let error = cache.replace_order(&replacement).unwrap_err();

    assert!(error.is::<VenueOrderIdOwnershipError>());
    assert_eq!(cache.order(&client_order_id).unwrap(), &order);
    assert_eq!(cache.client_order_id(&venue_order_id), Some(&owner_id));
    assert_eq!(cache.venue_order_id(&client_order_id), None);
}

#[rstest]
fn test_update_order_rejects_venue_fallback_when_event_client_id_differs(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let account_id = AccountId::from("SIM-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    update_order_with_event(&mut cache, &mut order, submitted);
    let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
    update_order_with_event(&mut cache, &mut order, accepted);
    let event_count = cache.order(&client_order_id).unwrap().event_count();

    let canceled = OrderEventAny::Canceled(build_order_canceled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        ClientOrderId::from("UNKNOWN"),
        Some(venue_order_id),
        Some(account_id),
    ));

    let err = cache.update_order(&canceled).unwrap_err();
    let cached_order = cache.order(&client_order_id).unwrap();

    assert!(matches!(
        err.downcast_ref::<OrderError>(),
        Some(OrderError::Invariant(_))
    ));
    assert_eq!(cached_order.status(), OrderStatus::Accepted);
    assert_eq!(cached_order.event_count(), event_count);
    assert_eq!(
        cache.client_order_id(&venue_order_id),
        Some(&client_order_id)
    );
}

fn update_order_with_event(
    cache: &mut Cache,
    order: &mut OrderAny,
    event: impl Into<OrderEventAny>,
) {
    let event = event.into();
    *order = cache.update_order(&event).unwrap();
}

#[rstest]
fn test_order_when_rejected(mut cache: Cache, audusd_sim: CurrencyPair) {
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    update_order_with_event(&mut cache, &mut order, submitted);

    let rejected = OrderEventAny::Rejected(OrderRejected::default());
    update_order_with_event(&mut cache, &mut order, rejected);

    // check the status change of the cached order
    let cached_order = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(cached_order.status(), OrderStatus::Rejected);

    let result = cache.order(&order.client_order_id()).unwrap();

    assert!(order.is_closed());
    assert_eq!(&*result, &order);
    drop(result);
    assert_orders_eq(&cache.orders(None, None, None, None, None), &[&order]);
    assert!(cache.orders_open(None, None, None, None, None).is_empty());
    assert_orders_eq(
        &cache.orders_closed(None, None, None, None, None),
        &[&order],
    );
    assert!(
        cache
            .orders_emulated(None, None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .orders_inflight(None, None, None, None, None)
            .is_empty()
    );
    assert!(cache.order_exists(&order.client_order_id()));
    assert!(!cache.is_order_open(&order.client_order_id()));
    assert!(cache.is_order_closed(&order.client_order_id()));
    assert!(!cache.is_order_emulated(&order.client_order_id()));
    assert!(!cache.is_order_inflight(&order.client_order_id()));
    assert!(!cache.is_order_pending_cancel_local(&order.client_order_id()));
    assert_eq!(cache.orders_open_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_closed_count(None, None, None, None, None), 1);
    assert_eq!(cache.orders_emulated_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_inflight_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);
}

#[rstest]
fn test_order_when_accepted(mut cache: Cache, audusd_sim: CurrencyPair) {
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    update_order_with_event(&mut cache, &mut order, submitted);

    let accepted = OrderEventAny::Accepted(OrderAccepted::default());
    update_order_with_event(&mut cache, &mut order, accepted);

    let result = cache.order(&order.client_order_id()).unwrap();

    assert!(order.is_open());
    assert_eq!(&*result, &order);
    drop(result);
    assert_orders_eq(&cache.orders(None, None, None, None, None), &[&order]);
    assert_orders_eq(&cache.orders_open(None, None, None, None, None), &[&order]);
    assert!(cache.orders_closed(None, None, None, None, None).is_empty());
    assert!(
        cache
            .orders_emulated(None, None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .orders_inflight(None, None, None, None, None)
            .is_empty()
    );
    assert!(cache.order_exists(&order.client_order_id()));
    assert!(cache.is_order_open(&order.client_order_id()));
    assert!(!cache.is_order_closed(&order.client_order_id()));
    assert!(!cache.is_order_emulated(&order.client_order_id()));
    assert!(!cache.is_order_inflight(&order.client_order_id()));
    assert!(!cache.is_order_pending_cancel_local(&order.client_order_id()));
    assert_eq!(cache.orders_open_count(None, None, None, None, None), 1);
    assert_eq!(cache.orders_closed_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_emulated_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_inflight_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);
    assert_eq!(
        cache.client_order_id(&order.venue_order_id().unwrap()),
        Some(&order.client_order_id())
    );
    assert_eq!(
        cache.venue_order_id(&order.client_order_id()),
        Some(&order.venue_order_id().unwrap())
    );
}

#[rstest]
fn test_order_cancel_rejected_clears_pending_cancel_local(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    update_order_with_event(&mut cache, &mut order, submitted);

    let accepted = OrderEventAny::Accepted(OrderAccepted::default());
    update_order_with_event(&mut cache, &mut order, accepted);

    let pending_cancel = OrderEventAny::PendingCancel(OrderPendingCancel::default());
    update_order_with_event(&mut cache, &mut order, pending_cancel);
    cache.update_order_pending_cancel_local(&order);
    assert!(cache.is_order_pending_cancel_local(&order.client_order_id()));

    let cancel_rejected = OrderEventAny::CancelRejected(OrderCancelRejected::default());
    update_order_with_event(&mut cache, &mut order, cancel_rejected);

    assert!(order.is_open());
    assert!(!cache.is_order_pending_cancel_local(&order.client_order_id()));
}

#[rstest]
#[case::cancel(
    OrderEventAny::PendingCancel(OrderPendingCancel::default()),
    OrderEventAny::CancelRejected(OrderCancelRejected::default())
)]
#[case::modify(
    OrderEventAny::PendingUpdate(OrderPendingUpdate::default()),
    OrderEventAny::ModifyRejected(OrderModifyRejected::default())
)]
fn test_order_rejected_request_restores_submitted_indexes(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] pending: OrderEventAny,
    #[case] rejected: OrderEventAny,
) {
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    update_order_with_event(&mut cache, &mut order, submitted);

    let is_cancel = matches!(pending, OrderEventAny::PendingCancel(_));
    update_order_with_event(&mut cache, &mut order, pending);
    if is_cancel {
        cache.update_order_pending_cancel_local(&order);
        assert!(cache.is_order_pending_cancel_local(&client_order_id));
    }

    assert!(cache.is_order_open(&client_order_id));
    assert_orders_eq(&cache.orders_open(None, None, None, None, None), &[&order]);
    assert!(cache.is_order_inflight(&client_order_id));

    update_order_with_event(&mut cache, &mut order, rejected);

    assert_eq!(order.status(), OrderStatus::Submitted);
    assert!(!order.is_open());
    assert!(!cache.is_order_open(&client_order_id));
    assert!(cache.orders_open(None, None, None, None, None).is_empty());
    assert!(!cache.is_order_closed(&client_order_id));
    assert!(cache.is_order_inflight(&client_order_id));
    assert_orders_eq(
        &cache.orders_inflight(None, None, None, None, None),
        &[&order],
    );
    assert!(!cache.is_order_pending_cancel_local(&client_order_id));

    let accepted = OrderEventAny::Accepted(OrderAccepted::default());
    update_order_with_event(&mut cache, &mut order, accepted);

    assert_eq!(order.status(), OrderStatus::Accepted);
    assert!(cache.is_order_open(&client_order_id));
    assert_orders_eq(&cache.orders_open(None, None, None, None, None), &[&order]);
    assert!(!cache.is_order_inflight(&client_order_id));
    assert!(
        cache
            .orders_inflight(None, None, None, None, None)
            .is_empty()
    );
}

#[rstest]
fn test_client_order_ids_filtering(mut cache: Cache) {
    // Build a small deterministic universe: 2 venues × 3 instruments × 2 orders
    let venue_a = Venue::from("VENUE-A");
    let _venue_b = Venue::from("VENUE-B");

    let mut generator = TestOrdersGenerator::new(OrderType::Limit);
    generator.add_venue_and_total_instruments(venue_a, 3);
    generator.add_venue_and_total_instruments(_venue_b, 3);
    generator.set_orders_per_instrument(2);

    let orders = generator.build();

    let _instrument_a0 = InstrumentId::from("SYMBOL-0.VENUE-A");

    // Sanity-check the generated volume: 2 × 3 × 2 = 12
    assert_eq!(orders.len(), 12);

    // Load into cache so indices are built on the fly
    for order in &orders {
        cache.add_order(order.clone(), None, None, false).unwrap();
    }

    // No filters - expect all orders
    assert_eq!(
        cache.client_order_ids(None, None, None, None).len(),
        orders.len()
    );

    // Venue only
    let expected_venue_a = orders
        .iter()
        .filter(|o| o.instrument_id().venue == venue_a)
        .count();
    assert_eq!(
        cache
            .client_order_ids(Some(&venue_a), None, None, None)
            .len(),
        expected_venue_a
    );

    // Venue + instrument
    let instrument_a0 = InstrumentId::from("SYMBOL-0.VENUE-A");
    assert_eq!(
        cache
            .client_order_ids(Some(&venue_a), Some(&instrument_a0), None, None)
            .len(),
        orders
            .iter()
            .filter(|o| o.instrument_id() == instrument_a0)
            .count()
    );
}

#[rstest]
fn test_position_ids_filtering(mut cache: Cache) {
    fn make_pair(id_str: &str) -> CurrencyPair {
        CurrencyPair::builder()
            .instrument_id(InstrumentId::from(id_str))
            .raw_symbol(Symbol::from(id_str))
            .base_currency(Currency::USD())
            .quote_currency(Currency::EUR())
            .price_precision(2)
            .size_precision(4)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.0001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap()
    }

    let venue_a = Venue::from("VENUE-A");
    let _venue_b = Venue::from("VENUE-B");

    // Build two open positions and one closed position across venues
    let instr_a0 = make_pair("PAIR-0.VENUE-A");
    let instr_b0 = make_pair("PAIR-0.VENUE-B");

    let base_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instr_a0.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1"))
        .build();

    let fill_a_event = TestOrderEventStubs::filled(
        &base_order,
        &InstrumentAny::CurrencyPair(instr_a0.clone()),
        None,
        Some(PositionId::new("POS-A")),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let fill_a = match fill_a_event {
        OrderEventAny::Filled(f) => f,
        _ => unreachable!(),
    };

    let pos_a = Position::new(&InstrumentAny::CurrencyPair(instr_a0.clone()), fill_a);

    // Second open position on venue B
    let order_b = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instr_b0.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1"))
        .build();

    let fill_b_event = TestOrderEventStubs::filled(
        &order_b,
        &InstrumentAny::CurrencyPair(instr_b0.clone()),
        None,
        Some(PositionId::new("POS-B")),
        None,
        None,
        None,
        None,
        None,
        None,
    );

    let fill_b = match fill_b_event {
        OrderEventAny::Filled(f) => f,
        _ => unreachable!(),
    };

    let pos_b = Position::new(&InstrumentAny::CurrencyPair(instr_b0), fill_b);

    // Closed position on venue A (side Flat + ts_closed)
    let mut pos_closed = pos_a.clone();
    pos_closed.id = PositionId::new("POS-C");
    pos_closed.side = PositionSide::Flat;
    pos_closed.ts_closed = Some(UnixNanos::from(1));

    // Insert into cache
    cache.add_position(&pos_a, OmsType::Netting).unwrap();
    cache.add_position(&pos_b, OmsType::Netting).unwrap();
    cache.add_position(&pos_closed, OmsType::Netting).unwrap();

    // Assertions
    assert_eq!(cache.position_ids(None, None, None, None).len(), 3);

    // Venue filter
    assert_eq!(
        cache.position_ids(Some(&venue_a), None, None, None).len(),
        2
    );

    // Venue + instrument filter
    assert_eq!(
        cache
            .position_ids(Some(&venue_a), Some(&instr_a0.id), None, None)
            .len(),
        2 // open + closed on venue A instrument
    );

    // Open / closed separation
    assert!(
        cache
            .position_open_ids(None, None, None, None)
            .contains(&pos_a.id)
    );
}

#[rstest]
fn test_order_when_filled(mut cache: Cache, audusd_sim: CurrencyPair) {
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    update_order_with_event(&mut cache, &mut order, submitted);

    let accepted = OrderEventAny::Accepted(OrderAccepted::default());
    update_order_with_event(&mut cache, &mut order, accepted);

    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order, filled);

    let result = cache.order(&order.client_order_id()).unwrap();

    assert_eq!(result.status(), OrderStatus::Filled);
    assert!(order.is_closed());
    assert_eq!(&*result, &order);
    drop(result);
    assert_orders_eq(&cache.orders(None, None, None, None, None), &[&order]);
    assert_orders_eq(
        &cache.orders_closed(None, None, None, None, None),
        &[&order],
    );
    assert!(cache.orders_open(None, None, None, None, None).is_empty());
    assert!(
        cache
            .orders_emulated(None, None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .orders_inflight(None, None, None, None, None)
            .is_empty()
    );
    assert!(cache.order_exists(&order.client_order_id()));
    assert!(!cache.is_order_open(&order.client_order_id()));
    assert!(cache.is_order_closed(&order.client_order_id()));
    assert!(!cache.is_order_emulated(&order.client_order_id()));
    assert!(!cache.is_order_inflight(&order.client_order_id()));
    assert!(!cache.is_order_pending_cancel_local(&order.client_order_id()));
    assert_eq!(cache.orders_open_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_closed_count(None, None, None, None, None), 1);
    assert_eq!(cache.orders_emulated_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_inflight_count(None, None, None, None, None), 0);
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);
    assert_eq!(
        cache.client_order_id(&order.venue_order_id().unwrap()),
        Some(&order.client_order_id())
    );
    assert_eq!(
        cache.venue_order_id(&order.client_order_id()),
        Some(&order.venue_order_id().unwrap())
    );
}

#[rstest]
fn test_get_general_when_empty(cache: Cache) {
    let result = cache.get("A").unwrap();
    assert!(result.is_none());
}

#[rstest]
fn test_add_general_when_value(mut cache: Cache) {
    let key = "A";
    let value = Bytes::from_static(&[0_u8]);
    cache.add(key, value.clone()).unwrap();
    let result = cache.get(key).unwrap();
    assert_eq!(result, Some(&value));
}

// Snapshot keys embed the position ID, so general keys must accept UTF-8
#[rstest]
fn test_add_and_get_general_when_key_is_non_ascii(mut cache: Cache) {
    let key = "cache://position-snapshots/\u{9f99}\u{867e}USDT-PERP.BINANCE-ALEX-000/0";
    let value = Bytes::from_static(&[0_u8]);
    cache.add(key, value.clone()).unwrap();
    let result = cache.get(key).unwrap();
    assert_eq!(result, Some(&value));
    assert_eq!(cache.general_keys().collect::<Vec<_>>(), vec![key]);
}

#[rstest]
fn test_orders_for_position(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    let position_id = PositionId::test_default();
    cache
        .add_order(order.clone(), Some(position_id), None, false)
        .unwrap();
    let result = cache.order(&order.client_order_id()).unwrap();
    assert_eq!(&*result, &order);
    drop(result);
    assert_orders_eq(&cache.orders_for_position(&position_id), &[&order]);
}

#[rstest]
fn test_correct_order_indexing(mut cache: Cache) {
    let binance = Venue::from("BINANCE");
    let bybit = Venue::from("BYBIT");
    let mut orders_generator = TestOrdersGenerator::new(OrderType::Limit);
    orders_generator.add_venue_and_total_instruments(bybit, 10);
    orders_generator.add_venue_and_total_instruments(binance, 10);
    orders_generator.set_orders_per_instrument(2);
    let orders = orders_generator.build();
    // There will be 2 Venues * 10 Instruments * 2 Orders = 40 Orders
    assert_eq!(orders.len(), 40);

    for order in orders {
        cache.add_order(order, None, None, false).unwrap();
    }

    assert_eq!(cache.orders(None, None, None, None, None).len(), 40);
    assert_eq!(cache.orders(Some(&bybit), None, None, None, None).len(), 20);
    assert_eq!(
        cache.orders(Some(&binance), None, None, None, None).len(),
        20
    );
    assert_eq!(
        cache
            .orders(
                Some(&bybit),
                Some(&InstrumentId::from("SYMBOL-0.BYBIT")),
                None,
                None,
                None,
            )
            .len(),
        2
    );
    assert_eq!(
        cache
            .orders(
                Some(&binance),
                Some(&InstrumentId::from("SYMBOL-0.BINANCE")),
                None,
                None,
                None,
            )
            .len(),
        2
    );
}

#[rstest]
#[case(3)]
#[case(64)]
fn test_cache_orders_returned_sorted_by_client_order_id(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] count: usize,
) {
    // The cache index is AHash-backed for fast lookup, so it iterates in
    // hasher-randomized order. The public Vec returns sort by client_order_id
    // so callers (e.g. own-book replay, cancel-all cascades) see the same
    // sequence across runs.
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let expected: Vec<_> = (0..count)
        .map(|i| ClientOrderId::from(format!("O-{i:03}").as_str()))
        .collect();

    for client_order_id in expected.iter().rev() {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100_000))
            .client_order_id(*client_order_id)
            .build();
        cache.add_order(order, None, None, false).unwrap();
    }

    let returned: Vec<ClientOrderId> = cache
        .orders(None, None, None, None, None)
        .iter()
        .map(|o| o.client_order_id())
        .collect();

    assert_eq!(returned, expected);
}

#[rstest]
#[case(None, None, None, None, None, &["O-A", "O-B", "O-C", "O-D", "O-E", "O-Z"])]
#[case(Some("VENUE-A"), None, None, None, None, &["O-A", "O-B", "O-C", "O-E", "O-Z"])]
#[case(None, Some("SYMBOL-1.VENUE-A"), None, None, None, &["O-A", "O-B", "O-E", "O-Z"])]
#[case(None, None, Some("S-001"), None, None, &["O-A", "O-B", "O-C", "O-D", "O-Z"])]
#[case(None, None, None, Some("SIM-002"), None, &["O-E"])]
#[case(None, None, None, None, Some(OrderSide::Sell), &["O-B"])]
#[case(Some("VENUE-A"), Some("SYMBOL-1.VENUE-A"), Some("S-001"), Some("SIM-001"), Some(OrderSide::Buy), &["O-A", "O-Z"])]
#[case(Some("VENUE-B"), Some("SYMBOL-1.VENUE-A"), None, None, None, &[])]
#[case(None, None, Some("S-001"), Some("SIM-002"), None, &[])]
#[case(Some("UNKNOWN"), None, None, None, None, &[])]
#[case(None, Some("UNKNOWN.VENUE-A"), None, None, None, &[])]
#[case(None, None, Some("UNKNOWN-001"), None, None, &[])]
#[case(None, None, None, Some("UNKNOWN-001"), None, &[])]
fn test_orders_filtered_results_and_borrows(
    #[case] venue: Option<&str>,
    #[case] instrument: Option<&str>,
    #[case] strategy: Option<&str>,
    #[case] account: Option<&str>,
    #[case] side: Option<OrderSide>,
    #[case] expected: &[&str],
    #[values(false, true)] refs: bool,
) {
    let mut cache = cache();

    for (id, instrument, side, strategy, account) in [
        (
            "O-Z",
            "SYMBOL-1.VENUE-A",
            OrderSide::Buy,
            "S-001",
            "SIM-001",
        ),
        (
            "O-E",
            "SYMBOL-1.VENUE-A",
            OrderSide::Buy,
            "S-002",
            "SIM-002",
        ),
        (
            "O-D",
            "SYMBOL-1.VENUE-B",
            OrderSide::Buy,
            "S-001",
            "SIM-001",
        ),
        (
            "O-C",
            "SYMBOL-2.VENUE-A",
            OrderSide::Buy,
            "S-001",
            "SIM-001",
        ),
        (
            "O-B",
            "SYMBOL-1.VENUE-A",
            OrderSide::Sell,
            "S-001",
            "SIM-001",
        ),
        (
            "O-A",
            "SYMBOL-1.VENUE-A",
            OrderSide::Buy,
            "S-001",
            "SIM-001",
        ),
    ] {
        let mut order = build_filter_order(
            InstrumentId::from(instrument),
            side,
            ClientOrderId::from(id),
            Some(StrategyId::from(strategy)),
            None,
        );
        cache.add_order(order.clone(), None, None, false).unwrap();
        promote_to_open(
            &mut cache,
            &mut order,
            AccountId::from(account),
            VenueOrderId::from(id),
        );
    }

    let venue = venue.map(Venue::from);
    let instrument = instrument.map(InstrumentId::from);
    let strategy = strategy.map(StrategyId::from);
    let account = account.map(AccountId::from);
    let expected: Vec<_> = expected.iter().map(|id| ClientOrderId::from(*id)).collect();

    let orders = if refs {
        cache.orders_refs(
            venue.as_ref(),
            instrument.as_ref(),
            strategy.as_ref(),
            account.as_ref(),
            side,
        )
    } else {
        cache.orders(
            venue.as_ref(),
            instrument.as_ref(),
            strategy.as_ref(),
            account.as_ref(),
            side,
        )
    };

    let actual: Vec<_> = orders.iter().map(|order| order.client_order_id()).collect();

    assert_eq!(actual, expected);

    for (id, cell) in &cache.orders {
        assert_eq!(cell.try_borrow_mut().is_err(), expected.contains(id));
    }

    drop(orders);

    for cell in cache.orders.values() {
        assert!(cell.try_borrow_mut().is_ok());
    }
}

#[rstest]
#[case(3)]
#[case(64)]
fn test_cache_positions_returned_sorted_by_position_id(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] count: usize,
) {
    // Mirror of test_cache_orders_returned_sorted_by_client_order_id for the
    // positions path; get_positions_for_ids now sorts by PositionId so the
    // own-book replay and reconciliation flows see a stable sequence.
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let expected: Vec<_> = (0..count)
        .map(|i| PositionId::new(format!("POS-{i:03}")))
        .collect();

    for position_id in expected.iter().rev() {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100_000))
            .build();
        let fill_event = TestOrderEventStubs::filled(
            &order,
            &instrument,
            None,
            Some(*position_id),
            None,
            None,
            None,
            None,
            None,
            None,
        );

        let fill = match fill_event {
            OrderEventAny::Filled(f) => f,
            _ => unreachable!(),
        };

        let position = Position::new(&instrument, fill);
        cache.add_position(&position, OmsType::Hedging).unwrap();
    }

    let returned: Vec<PositionId> = cache
        .positions(None, None, None, None, None)
        .iter()
        .map(|p| p.id)
        .collect();

    assert_eq!(returned, expected);
}

#[rstest]
fn test_add_position_with_non_ascii_symbol(mut cache: Cache) {
    // The OMS key embeds the instrument ID, so an ASCII check rejected these symbols
    let mut perp = crypto_perpetual_ethusdt();
    perp.id = InstrumentId::from("\u{9f99}\u{867e}USDT-PERP.BINANCE");
    let instrument = InstrumentAny::CryptoPerpetual(perp);
    cache.add_instrument(instrument.clone()).unwrap();

    let position_id = PositionId::new(format!("{}-{}", instrument.id(), StrategyId::from("S-001")));
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .build();
    let fill_event = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-OPEN-1")),
        Some(position_id),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        Some(UnixNanos::from(1_000_000_000)),
        None,
    );

    let fill = match fill_event {
        OrderEventAny::Filled(f) => f,
        _ => unreachable!(),
    };

    let position = Position::new(&instrument, fill);
    cache.add_position(&position, OmsType::Netting).unwrap();

    assert!(cache.position(&position_id).is_some());
}

#[rstest]
fn test_add_order_with_account_id_populates_account_index() {
    // Verify add_order populates account_orders index when account_id already set
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let account_id = AccountId::new("SIM-001");

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    // Set account_id before adding (e.g., order loaded from database)
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    order.apply(submitted).unwrap();

    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();

    // Verify order is in account_orders index
    assert!(cache.index.account_orders.contains_key(&account_id));
    assert!(
        cache
            .index
            .account_orders
            .get(&account_id)
            .unwrap()
            .contains(&client_order_id)
    );

    // Verify account-filtered query returns the order
    let orders_for_account = cache.orders(None, None, None, Some(&account_id), None);
    assert_eq!(orders_for_account.len(), 1);
    assert!(orders_contains(&orders_for_account, &order));
}

#[rstest]
fn test_metadata_persistence_failure_keeps_memory_updates() {
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    database.fail_persistence_io = true;
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let value = Bytes::from_static(b"cached-data");
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let synthetic = SyntheticInstrument::default();
    let account = cash_account_with_balance(Currency::USD());

    cache.add("policy/data", value.clone()).unwrap();
    cache.add_currency(Currency::USD()).unwrap();
    cache.add_instrument(instrument.clone()).unwrap();
    cache.add_synthetic(synthetic.clone()).unwrap();
    cache.add_account(account.clone()).unwrap();

    assert_eq!(cache.get("policy/data").unwrap(), Some(&value));
    assert_eq!(
        cache.currency(&Currency::USD().code),
        Some(&Currency::USD())
    );
    assert_eq!(
        cache.currency(&Currency::AUD().code),
        Some(&Currency::AUD())
    );
    assert_eq!(cache.instrument(&instrument.id()), Some(&instrument));
    assert_eq!(cache.synthetic(&synthetic.id), Some(&synthetic));
    assert_eq!(
        serde_json::to_value(&*cache.account(&account.id()).unwrap()).unwrap(),
        serde_json::to_value(&account).unwrap()
    );
    assert_eq!(
        calls.lock().metadata_writes,
        vec![
            "add",
            "add_currency",
            "add_currency",
            "add_instrument",
            "add_synthetic",
            "add_account"
        ]
    );
}

#[rstest]
fn test_funding_persistence_failure_keeps_every_update() {
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    database.fail_market_data = true;

    let config = CacheConfig {
        save_market_data: true,
        ..Default::default()
    };

    let mut cache = Cache::new(Some(config), Some(Box::new(database)));
    let id = InstrumentId::from("BTCUSDT.BINANCE");
    let updates = [funding_rate_with_ts(id, 17), funding_rate_with_ts(id, 29)];

    cache.add_funding_rates(&updates).unwrap();

    assert_eq!(cache.funding_rate(&id), Some(&updates[1]));
    assert_eq!(cache.funding_rate_at_index(&id, 1), Some(&updates[0]));
    assert_eq!(
        calls.lock().market_data_writes,
        vec!["add_funding_rate", "add_funding_rate"]
    );
}

#[rstest]
fn test_market_data_persistence_failure_keeps_cache_current(#[values(false, true)] bulk: bool) {
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    database.fail_market_data = true;

    let config = CacheConfig {
        save_market_data: true,
        ..Default::default()
    };

    let mut cache = Cache::new(Some(config), Some(Box::new(database)));
    let quotes = [quote_tick_with_ts(11), quote_tick_with_ts(22)];
    let trades = [trade_tick_with_ts(33), trade_tick_with_ts(44)];
    let bars = [bar_with_ts(55), bar_with_ts(66)];
    let book = OrderBook::new(quotes[0].instrument_id, BookType::L2_MBP);
    cache.add_order_book(book).unwrap();
    if bulk {
        cache.add_quotes(&quotes).unwrap();
        cache.add_trades(&trades).unwrap();
        cache.add_bars(&bars).unwrap();
    } else {
        for quote in quotes {
            cache.add_quote(quote).unwrap();
        }

        for trade in trades {
            cache.add_trade(trade).unwrap();
        }

        for bar in bars {
            cache.add_bar(bar).unwrap();
        }
    }

    assert_eq!(cache.quote(&quotes[0].instrument_id), Some(&quotes[1]));
    assert_eq!(
        cache.quote_at_index(&quotes[0].instrument_id, 1),
        Some(&quotes[0])
    );
    assert_eq!(cache.trade(&trades[0].instrument_id), Some(&trades[1]));
    assert_eq!(
        cache.trade_at_index(&trades[0].instrument_id, 1),
        Some(&trades[0])
    );
    assert_eq!(cache.bar(&bars[0].bar_type), Some(&bars[1]));
    assert_eq!(cache.bar_at_index(&bars[0].bar_type, 1), Some(&bars[0]));
    assert_eq!(
        cache
            .order_book(&quotes[0].instrument_id)
            .unwrap()
            .instrument_id,
        quotes[0].instrument_id
    );
    assert_eq!(
        calls.lock().market_data_writes,
        vec![
            "add_order_book",
            "add_quote",
            "add_quote",
            "add_trade",
            "add_trade",
            "add_bar",
            "add_bar"
        ]
    );
}

#[rstest]
#[case::all(
    true,
    None,
    &[
        "add_order_book",
        "add_quote",
        "add_quote",
        "add_trade",
        "add_trade",
        "add_bar",
        "add_bar",
        "add_bar",
        "add_funding_rate",
        "add_funding_rate",
    ],
)]
#[case::quotes(true, Some(vec![NautilusDataType::QuoteTick]), &["add_quote", "add_quote"])]
#[case::trades(true, Some(vec![NautilusDataType::TradeTick]), &["add_trade", "add_trade"])]
#[case::bars(true, Some(vec![NautilusDataType::Bar]), &["add_bar", "add_bar", "add_bar"])]
#[case::funding_rates(
    true,
    Some(vec![NautilusDataType::FundingRateUpdate]),
    &["add_funding_rate", "add_funding_rate"],
)]
#[case::mixed(
    true,
    Some(vec![NautilusDataType::QuoteTick, NautilusDataType::OptionGreeks, NautilusDataType::Bar]),
    &["add_quote", "add_quote", "add_bar", "add_bar", "add_bar"],
)]
#[case::ignored(true, Some(vec![NautilusDataType::OptionGreeks]), &[])]
#[case::empty(true, Some(Vec::new()), &[])]
#[case::disabled(false, Some(vec![NautilusDataType::Bar]), &[])]
fn test_market_data_persistence_filter(
    #[case] save_market_data: bool,
    #[case] market_data_types: Option<Vec<NautilusDataType>>,
    #[case] expected_writes: &[&str],
) {
    let (database, calls) = SnapshotBlobTestDatabase::database_recorder();

    let config = CacheConfig {
        save_market_data,
        market_data_types,
        ..Default::default()
    };

    let mut cache = Cache::new(Some(config), Some(Box::new(database)));
    let quotes = [quote_tick_with_ts(11), quote_tick_with_ts(22)];
    let trades = [trade_tick_with_ts(33), trade_tick_with_ts(44)];
    let bars = [bar_with_ts(55), bar_with_ts(66), bar_with_ts(77)];
    let instrument_id = quotes[0].instrument_id;
    let book = OrderBook::new(instrument_id, BookType::L2_MBP);

    let funding_rates = [
        funding_rate_with_ts(instrument_id, 88),
        funding_rate_with_ts(instrument_id, 99),
    ];

    cache.add_order_book(book).unwrap();
    cache.add_quote(quotes[0]).unwrap();
    cache.add_quotes(&quotes[1..]).unwrap();
    cache.add_trade(trades[0]).unwrap();
    cache.add_trades(&trades[1..]).unwrap();
    cache.add_bar(bars[1]).unwrap();
    cache.add_bars(&bars[2..]).unwrap();
    cache.add_bar_historical(bars[0]).unwrap();
    cache.add_funding_rates(&funding_rates).unwrap();

    assert_eq!(calls.lock().market_data_writes.as_slice(), expected_writes);
    assert_eq!(
        cache
            .order_book(&instrument_id)
            .map(|book| book.instrument_id),
        Some(instrument_id)
    );
    assert_eq!(
        cache.quotes(&quotes[0].instrument_id),
        Some(vec![quotes[1], quotes[0]])
    );
    assert_eq!(
        cache.trades(&trades[0].instrument_id),
        Some(vec![trades[1], trades[0]])
    );
    assert_eq!(
        cache.bars(&bars[0].bar_type),
        Some(vec![bars[2], bars[1], bars[0]])
    );
    assert_eq!(cache.funding_rate(&instrument_id), Some(&funding_rates[1]));
    assert_eq!(
        cache.funding_rate_at_index(&instrument_id, 1),
        Some(&funding_rates[0])
    );
}

#[rstest]
#[case("GreeksData", true, false)]
#[case("YieldCurve", false, true)]
fn test_market_data_persistence_filter_selects_custom_type(
    #[case] type_name: &str,
    #[case] persists_greeks: bool,
    #[case] persists_curve: bool,
) {
    let database = SnapshotBlobTestDatabase::default();
    let stored_greeks = database.greeks.clone();
    let stored_curves = database.yield_curves.clone();

    let config = CacheConfig {
        save_market_data: true,
        market_data_types: Some(vec![NautilusDataType::Custom {
            type_name: type_name.to_owned(),
        }]),
        ..Default::default()
    };

    let mut cache = Cache::new(Some(config), Some(Box::new(database)));
    let greeks = GreeksData::default();
    let curve = YieldCurve::default();

    cache.add_greeks(greeks.clone()).unwrap();
    cache.add_yield_curve(curve.clone()).unwrap();

    assert_eq!(
        stored_greeks.lock().get(&greeks.instrument_id),
        persists_greeks.then_some(&greeks),
    );
    assert_eq!(
        stored_curves.lock().get(&curve.curve_name),
        persists_curve.then_some(&curve),
    );
    assert_eq!(cache.greeks(&greeks.instrument_id), Some(greeks));
    assert_eq!(cache.yield_curve_ref(&curve.curve_name), Some(&curve));
}

#[rstest]
fn test_add_bar_historical_persistence_failure_keeps_ordered_history() {
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    database.fail_market_data = true;

    let config = CacheConfig {
        save_market_data: true,
        ..Default::default()
    };

    let mut cache = Cache::new(Some(config), Some(Box::new(database)));
    let older = bar_with_ts(55);
    let newer = bar_with_ts(66);

    cache.add_bar(newer).unwrap();
    cache.add_bar_historical(older).unwrap();

    assert_eq!(cache.bar(&newer.bar_type), Some(&newer));
    assert_eq!(cache.bar_at_index(&older.bar_type, 1), Some(&older));
    assert_eq!(calls.lock().market_data_writes, vec!["add_bar", "add_bar"]);
}

#[rstest]
fn test_cache_persistence_error_obeys_shutdown_on_error(#[values(false, true)] shutdown: bool) {
    let _guard = init_logging(
        TraderId::from("TRADER-001"),
        UUID4::new(),
        LoggerConfig::default(),
        FileWriterConfig::default(),
    )
    .unwrap();
    arm_shutdown_on_error(shutdown);
    let result = handle_persistence_result(
        "persist sample",
        Err(anyhow::anyhow!("background unavailable")),
    );
    let trigger = take_shutdown_on_error_trigger();
    disarm_shutdown_on_error();
    result.unwrap();

    if shutdown {
        assert_eq!(
            trigger.unwrap().message,
            "Failed to persist sample: background unavailable"
        );
    } else {
        assert_eq!(trigger, None);
    }
}

#[cfg(feature = "defi")]
#[rstest]
fn test_cache_persistence_integrity_rejection_remains_an_error() {
    let result = handle_persistence_result(
        "persist instrument",
        Err(IntegrityError("conflicting identity".to_string()).into()),
    );
    let error = result.unwrap_err();
    assert!(error.is::<IntegrityError>());
    assert_eq!(
        error.to_string(),
        "DeFi currency integrity: conflicting identity"
    );
}

#[rstest]
fn test_add_order_list() {
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    let order_list_id = OrderListId::new("OL-001");

    let order_list = OrderList::new(
        order_list_id,
        instrument.id(),
        order.strategy_id(),
        vec![order.client_order_id()],
        UnixNanos::default(),
    );

    cache.add_order_list(order_list.clone()).unwrap();

    assert!(cache.order_list_exists(&order_list_id));
    assert_eq!(cache.order_list(&order_list_id), Some(&order_list));
    assert!(
        cache
            .order_lists(None, None, None, None)
            .contains(&&order_list)
    );
}

#[rstest]
fn test_try_order_list_when_empty(cache: Cache) {
    let order_list_id = OrderListId::new("OL-MISSING");

    let err = cache.try_order_list(&order_list_id).unwrap_err();

    assert_eq!(err, OrderListLookupError::not_found(order_list_id));
    assert_eq!(
        err.to_string(),
        format!("{ORDER_LIST_NOT_FOUND}: {order_list_id}")
    );
}

#[rstest]
fn test_try_order_list_when_added() {
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    let order_list_id = OrderListId::new("OL-001");

    let order_list = OrderList::new(
        order_list_id,
        instrument.id(),
        order.strategy_id(),
        vec![order.client_order_id()],
        UnixNanos::default(),
    );

    cache.add_order_list(order_list.clone()).unwrap();

    let result = cache.try_order_list(&order_list_id).unwrap();

    assert_eq!(result, &order_list);
}

#[rstest]
fn test_add_order_list_when_already_exists_errors() {
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    let order_list_id = OrderListId::new("OL-001");

    let order_list = OrderList::new(
        order_list_id,
        instrument.id(),
        order.strategy_id(),
        vec![order.client_order_id()],
        UnixNanos::default(),
    );

    cache.add_order_list(order_list.clone()).unwrap();
    let result = cache.add_order_list(order_list);

    assert!(result.is_err());
}

#[rstest]
fn test_cache_positions_when_no_database(mut cache: Cache) {
    assert!(futures::executor::block_on(cache.cache_positions()).is_ok());
}

#[rstest]
fn test_position_when_empty(cache: Cache) {
    let position_id = PositionId::from("1");
    let result = cache.position(&position_id);
    assert!(result.is_none());
    assert!(!cache.position_exists(&position_id));
}

#[rstest]
fn test_try_position_when_empty(cache: Cache) {
    let position_id = PositionId::from("P-MISSING");

    let err = cache.try_position(&position_id).unwrap_err();

    assert_eq!(err, PositionLookupError::not_found(position_id));
    assert_eq!(
        err.to_string(),
        format!("{POSITION_NOT_FOUND}: {position_id}")
    );
}

#[rstest]
fn test_position_when_some(mut cache: Cache, audusd_sim: CurrencyPair) {
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        Some(PositionId::new("P-123456")),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&audusd_sim, filled.into());
    cache.add_position(&position, OmsType::Netting).unwrap();

    let result = cache.position(&position.id).unwrap();
    assert_eq!(result, position);
    assert!(cache.position_exists(&position.id));
    assert_eq!(
        cache.position_id(&order.client_order_id()),
        Some(&position.id)
    );
    let open = cache.positions_open(None, None, None, None, None);
    assert_eq!(open.len(), 1);
    assert_eq!(open[0], position);
    assert!(
        cache
            .positions_closed(None, None, None, None, None)
            .is_empty()
    );
    assert_eq!(cache.positions_open_count(None, None, None, None, None), 1);
    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        0
    );
}

#[rstest]
fn test_try_position_when_some(mut cache: Cache, audusd_sim: CurrencyPair) {
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        Some(PositionId::new("P-123456")),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&audusd_sim, filled.into());
    cache.add_position(&position, OmsType::Netting).unwrap();

    let result = cache.try_position(&position.id).unwrap();

    assert_eq!(result, position);
}

#[rstest]
#[case::ordered(vec![0, 1, 2], vec![1, 2, 3])]
#[case::reversed(vec![2, 1, 0], vec![3, 3, 3])]
#[case::reordered(vec![1, 0, 2, 1], vec![2, 2, 3, 3])]
#[case::repeated(vec![0, 0, 1, 2], vec![1, 1, 2, 3])]
fn test_replay_contains_fill_with_retained_history(
    #[case] queries: Vec<usize>,
    #[case] expected_offsets: Vec<usize>,
) {
    let fills = ["T-REPLAY-1", "T-REPLAY-2", "T-REPLAY-3"].map(|id| {
        OrderFilledSpec::builder()
            .trade_id(TradeId::from(id))
            .build()
    });

    let events = fills.clone().map(PositionReplayEvent::Filled);
    let mut offset = 0;
    let results: Vec<_> = queries
        .into_iter()
        .map(|index| {
            let found = Cache::replay_contains_fill(&events, &fills[index], &mut offset);
            (found, offset)
        })
        .collect();

    let expected: Vec<_> = expected_offsets
        .into_iter()
        .map(|offset| (true, offset))
        .collect();

    assert_eq!(results, expected);
}

#[rstest]
fn test_replay_contains_fill_missing_event_preserves_cursor() {
    let fill = OrderFilledSpec::builder().build();
    let mut missing = fill.clone();
    missing.trade_id = TradeId::from("T-MISSING");
    let events = [PositionReplayEvent::Filled(fill.clone())];
    let mut offset = 0;

    let missing_before = Cache::replay_contains_fill(&events, &missing, &mut offset);
    let offset_before = offset;
    let found = Cache::replay_contains_fill(&events, &fill, &mut offset);
    let missing_after = Cache::replay_contains_fill(&events, &missing, &mut offset);

    assert!(!missing_before);
    assert_eq!(offset_before, 0);
    assert!(found);
    assert!(!missing_after);
    assert_eq!(offset, 1);
}

#[rstest]
fn test_replay_contains_fill_requires_full_event_match(
    #[values("quantity", "price", "commission", "causation", "info")] field: &str,
    #[values(0, 1)] mut offset: usize,
) {
    let fill = OrderFilledSpec::builder()
        .commission(Money::from("0.47 USD"))
        .info(IndexMap::from([(
            Ustr::from("source"),
            Ustr::from("original"),
        )]))
        .build();
    let mut changed = fill.clone();
    match field {
        "quantity" => changed.last_qty = Quantity::from(99_999),
        "price" => changed.last_px = Price::from("1.00001"),
        "commission" => changed.commission = Some(Money::from("0.13 USD")),
        "causation" => changed.causation_id = Some(UUID4::new()),
        "info" => changed.info.as_mut().unwrap()[&Ustr::from("source")] = Ustr::from("corrected"),
        _ => unreachable!(),
    }

    let events = [PositionReplayEvent::Filled(fill)];
    let expected_offset = offset;

    let found = Cache::replay_contains_fill(&events, &changed, &mut offset);

    assert!(!found);
    assert_eq!(offset, expected_offset);
}

#[rstest]
fn test_position_mut_returns_none_for_missing_position(mut cache: Cache) {
    let position_id = PositionId::from("P-MISSING");
    assert!(cache.position_mut(&position_id).is_none());
}

#[rstest]
fn test_position_owned_returns_none_for_missing_position(cache: Cache) {
    let position_id = PositionId::from("P-MISSING");
    assert!(cache.position_owned(&position_id).is_none());
}

#[rstest]
fn test_position_mut_writes_propagate_to_subsequent_reads(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        Some(PositionId::new("P-MUT-1")),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&audusd_sim, filled.into());
    let position_id = position.id;
    cache.add_position(&position, OmsType::Netting).unwrap();

    cache.position_mut(&position_id).unwrap().quantity = Quantity::from(7);

    assert_eq!(
        cache.position(&position_id).unwrap().quantity,
        Quantity::from(7)
    );
}

#[rstest]
fn test_position_owned_returns_independent_snapshot(mut cache: Cache, audusd_sim: CurrencyPair) {
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        Some(PositionId::new("P-OWN-1")),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&audusd_sim, filled.into());
    let position_id = position.id;
    let original_quantity = position.quantity;
    cache.add_position(&position, OmsType::Netting).unwrap();

    let snapshot = cache.position_owned(&position_id).unwrap();

    cache.position_mut(&position_id).unwrap().quantity = Quantity::from(7);

    assert_eq!(snapshot.quantity, original_quantity);
    assert_eq!(
        cache.position(&position_id).unwrap().quantity,
        Quantity::from(7)
    );
}

#[rstest]
fn test_update_position_reuses_existing_cell(mut cache: Cache, audusd_sim: CurrencyPair) {
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        Some(PositionId::new("P-REUSE-1")),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&audusd_sim, filled.into());
    let position_id = position.id;
    cache.add_position(&position, OmsType::Netting).unwrap();

    let cell_ptr_before = cache.positions.get(&position_id).unwrap().as_ptr();

    let mut updated = position.clone();
    updated.quantity = Quantity::from(50_000);
    cache.update_position(&updated).unwrap();

    let cell_ptr_after = cache.positions.get(&position_id).unwrap().as_ptr();

    assert_eq!(
        cell_ptr_before, cell_ptr_after,
        "update_position must reuse the existing cell"
    );
    assert_eq!(
        cache.position(&position_id).unwrap().quantity,
        Quantity::from(50_000)
    );
}

#[rstest]
fn test_update_position_refuses_purged_position(mut cache: Cache, audusd_sim: CurrencyPair) {
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        Some(PositionId::new("P-PURGED-UPDATE")),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let mut position = Position::new(&audusd_sim, filled.into());
    let position_id = position.id;
    let venue = position.instrument_id.venue;
    let instrument_id = position.instrument_id;
    let strategy_id = position.strategy_id;
    let account_id = position.account_id;
    cache.add_position(&position, OmsType::Netting).unwrap();

    let close_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-2"))
        .build();
    let close_filled = TestOrderEventStubs::filled(
        &close_order,
        &audusd_sim,
        Some(TradeId::new("T-PURGED-UPDATE-CLOSE")),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    position.apply(&close_filled.into());
    cache.update_position(&position).unwrap();
    cache.purge_position(position_id, false).unwrap();

    let error = cache.update_position(&position).unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("Cannot update position {position_id}: not found in cache")
    );
    assert!(cache.position(&position_id).is_none());
    assert!(!cache.index.positions.contains(&position_id));
    assert!(!cache.index.positions_open.contains(&position_id));
    assert!(!cache.index.positions_closed.contains(&position_id));
    assert!(
        cache
            .positions(Some(&venue), None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .positions(None, Some(&instrument_id), None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .positions(None, None, Some(&strategy_id), None, None)
            .is_empty()
    );
    assert!(
        cache
            .positions(None, None, None, Some(&account_id), None)
            .is_empty()
    );
    assert!(cache.check_integrity());
}

#[rstest]
fn test_update_position_refuses_never_added_position(mut cache: Cache, audusd_sim: CurrencyPair) {
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        Some(PositionId::new("P-NEVER-ADDED")),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&audusd_sim, filled.into());
    let position_id = position.id;

    let error = cache.update_position(&position).unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("Cannot update position {position_id}: not found in cache")
    );
    assert!(cache.positions.is_empty());
    assert!(cache.index.positions.is_empty());
    assert!(cache.index.positions_open.is_empty());
    assert!(cache.index.positions_closed.is_empty());
    assert!(cache.check_integrity());
}

#[rstest]
fn test_update_position_moves_held_position_to_closed_index(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        Some(PositionId::new("P-HELD-UPDATE")),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let mut position = Position::new(&audusd_sim, filled.into());
    let position_id = position.id;

    cache.add_position(&position, OmsType::Netting).unwrap();

    let close_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-3"))
        .build();
    let close_filled = TestOrderEventStubs::filled(
        &close_order,
        &audusd_sim,
        Some(TradeId::new("T-HELD-UPDATE-CLOSE")),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    position.apply(&close_filled.into());

    cache.update_position(&position).unwrap();

    assert!(cache.position(&position_id).unwrap().is_closed());
    assert!(!cache.index.positions_open.contains(&position_id));
    assert!(cache.index.positions_closed.contains(&position_id));
}

#[rstest]
#[case::increase(OrderSide::Buy, Quantity::from(25_000), false)]
#[case::close(OrderSide::Sell, Quantity::from(100_000), true)]
fn test_update_position_from_fill_applies_to_canonical_state(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] side: OrderSide,
    #[case] last_qty: Quantity,
    #[case] expected_closed: bool,
    #[values(false, true)] missing_position_id: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let opening_fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::new("O-IN-PLACE-OPEN"))
        .trade_id(TradeId::new("T-IN-PLACE-OPEN"))
        .position_id(PositionId::new("P-IN-PLACE"))
        .last_px(Price::from("1.00000"))
        .liquidity_side(LiquiditySide::Maker)
        .commission(Money::from("1 USD"))
        .build();
    let position = Position::new(&instrument, opening_fill);
    let position_id = position.id;
    cache.add_position(&position, OmsType::Netting).unwrap();

    {
        let mut cached = cache.position_mut(&position_id).unwrap();
        cached.events.reserve(4);
        cached.replay_events.reserve(4);
    }

    let (events_ptr, replay_events_ptr) = {
        let cached = cache.position(&position_id).unwrap();
        (cached.events.as_ptr(), cached.replay_events.as_ptr())
    };

    let fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::new("O-IN-PLACE-UPDATE"))
        .trade_id(TradeId::new("T-IN-PLACE-UPDATE"))
        .order_side(side)
        .last_qty(last_qty)
        .last_px(Price::from("1.00010"))
        .liquidity_side(LiquiditySide::Maker)
        .position_id(position_id)
        .commission(Money::from("2 USD"))
        .build();
    let mut expected = position;
    expected.apply(&fill);
    let expected_state = expected.clone_without_events();

    let mut actual = fill;
    if missing_position_id {
        actual.position_id = None;
    }

    let state = cache
        .update_position_from_fill(position_id, &actual)
        .unwrap();

    let cached = cache.position(&position_id).unwrap();
    assert_eq!(
        serde_json::to_value(&*cached).unwrap(),
        serde_json::to_value(&expected).unwrap(),
    );
    assert_eq!(
        serde_json::to_value(&state).unwrap(),
        serde_json::to_value(&expected_state).unwrap(),
    );
    assert_eq!(cached.events.as_ptr(), events_ptr);
    assert_eq!(cached.replay_events.as_ptr(), replay_events_ptr);
    assert_eq!(cached.is_closed(), expected_closed);
    assert_eq!(cache.is_position_closed(&position_id), expected_closed);
    assert_eq!(cache.is_position_open(&position_id), !expected_closed);
}

fn funding_adjustment(position: &Position, pnl: &str) -> PositionAdjusted {
    PositionAdjusted::new(
        position.trader_id,
        position.strategy_id,
        position.instrument_id,
        position.id,
        position.account_id,
        PositionAdjustmentType::Funding,
        None,
        Some(Money::from(pnl)),
        Some("funding_settlement:test".into()),
        UUID4::new(),
        UnixNanos::from(2),
        UnixNanos::from(2),
    )
}

#[rstest]
fn test_update_position_from_adjustment_applies_in_place_and_reverts(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[values(false, true)] persistence_failure: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let opening_fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::new("O-ADJ-OPEN"))
        .trade_id(TradeId::new("T-ADJ-OPEN"))
        .position_id(PositionId::new("P-ADJ"))
        .last_px(Price::from("1.00000"))
        .liquidity_side(LiquiditySide::Maker)
        .commission(Money::from("1 USD"))
        .build();
    let position = Position::new(&instrument, opening_fill);
    let position_id = position.id;
    cache.add_position(&position, OmsType::Netting).unwrap();
    if persistence_failure {
        cache.set_database(Box::new(SnapshotBlobTestDatabase::fail_update_position()));
    }

    {
        let mut cached = cache.position_mut(&position_id).unwrap();
        cached.adjustments.reserve(4);
        cached.replay_events.reserve(4);
    }

    let (adjustments_ptr, replay_events_ptr) = {
        let cached = cache.position(&position_id).unwrap();
        (cached.adjustments.as_ptr(), cached.replay_events.as_ptr())
    };

    let adjustment = funding_adjustment(&position, "-3 USD");
    let mut expected = position.clone();
    expected.apply_adjustment(adjustment).unwrap();
    let prior = position.clone_without_events();

    cache
        .update_position_from_adjustment(position_id, adjustment)
        .unwrap();

    {
        let cached = cache.position(&position_id).unwrap();
        assert_eq!(
            serde_json::to_value(&*cached).unwrap(),
            serde_json::to_value(&expected).unwrap(),
        );
        assert_eq!(cached.adjustments.as_ptr(), adjustments_ptr);
        assert_eq!(cached.replay_events.as_ptr(), replay_events_ptr);
        assert!(cache.is_position_open(&position_id));
    }

    cache.revert_position_adjustment(&prior).unwrap();

    assert!(cache.is_position_open(&position_id));
    let cached = cache.position(&position_id).unwrap();
    assert_eq!(
        serde_json::to_value(&*cached).unwrap(),
        serde_json::to_value(&position).unwrap(),
    );
}

#[rstest]
fn test_update_position_from_adjustment_refuses_unknown_position(audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::new("O-ADJ-UNKNOWN"))
        .trade_id(TradeId::new("T-ADJ-UNKNOWN"))
        .position_id(PositionId::new("P-ADJ-UNKNOWN"))
        .last_px(Price::from("1.0"))
        .liquidity_side(LiquiditySide::Maker)
        .commission(Money::from("1 USD"))
        .build();
    let position = Position::new(&instrument, fill);
    let mut cache = Cache::default();

    let error = cache
        .update_position_from_adjustment(position.id, funding_adjustment(&position, "-3 USD"))
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("Cannot update position {}: not found in cache", position.id),
    );
    assert!(cache.positions.is_empty());
}

#[rstest]
fn test_update_position_from_fill_refuses_unknown_position(audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let position_id = PositionId::new("P-IN-PLACE-UNKNOWN");
    let fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::new("O-IN-PLACE-UNKNOWN"))
        .trade_id(TradeId::new("T-IN-PLACE-UNKNOWN"))
        .last_px(Price::from("1.0"))
        .liquidity_side(LiquiditySide::Maker)
        .position_id(position_id)
        .commission(Money::from("2 USD"))
        .build();
    let mut cache = Cache::default();

    let error = cache
        .update_position_from_fill(position_id, &fill)
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("Cannot update position {position_id}: not found in cache"),
    );
    assert!(cache.positions.is_empty());
    assert!(cache.index.positions_open.is_empty());
    assert!(cache.index.positions_closed.is_empty());
}

#[rstest]
fn test_update_position_from_fill_duplicate_leaves_canonical_state_unchanged(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let position_id = PositionId::new("P-IN-PLACE-DUPLICATE");
    let fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::new("O-IN-PLACE-DUPLICATE"))
        .trade_id(TradeId::new("T-IN-PLACE-DUPLICATE"))
        .last_px(Price::from("1.0"))
        .liquidity_side(LiquiditySide::Maker)
        .position_id(position_id)
        .commission(Money::from("2 USD"))
        .build();
    let position = Position::new(&instrument, fill.clone());
    cache.add_position(&position, OmsType::Netting).unwrap();
    let (database, calls) = SnapshotBlobTestDatabase::database_recorder();
    cache.set_database(Box::new(database));

    let summary = cache.update_position_from_fill(position_id, &fill).unwrap();
    assert_eq!(
        serde_json::to_value(summary).unwrap(),
        serde_json::to_value(position.clone_without_events()).unwrap(),
    );
    assert!(
        cache
            .update_position_from_fill_if_applied(position_id, &fill)
            .unwrap()
            .is_none()
    );

    let cached = cache.position(&position_id).unwrap();
    assert_eq!(
        serde_json::to_value(&*cached).unwrap(),
        serde_json::to_value(&position).unwrap(),
    );
    assert_eq!(calls.lock().position_updates, 0);
    assert!(cache.is_position_open(&position_id));
    assert!(!cache.is_position_closed(&position_id));
}

#[rstest]
fn test_update_position_from_fill_rejection_preserves_canonical_state(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let opening = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .position_id(PositionId::from("P-REJECT-FILL"))
        .build();
    let position = Position::new(&instrument, opening.clone());
    cache.add_position(&position, OmsType::Netting).unwrap();
    let mut invalid = opening;
    invalid.client_order_id = ClientOrderId::from("O-DUPLICATE-OTHER");
    invalid.event_id = UUID4::new();

    let result = cache.update_position_from_fill(position.id, &invalid);

    assert_eq!(
        result.unwrap_err().to_string(),
        "`fill.trade_id` already contained in `trade_ids`"
    );
    assert_eq!(
        serde_json::to_value(&*cache.position(&position.id).unwrap()).unwrap(),
        serde_json::to_value(&position).unwrap()
    );
    assert!(cache.is_position_open(&position.id));
    assert!(!cache.is_position_closed(&position.id));
}

// -- DATA ------------------------------------------------------------------------------------

/// A stored record never displaces a registered definition, and the cache takes the registry's.
///
/// `Money` decoded from a payload resolves through the registry, so a cache map holding a different
/// definition for the same code would disagree with every decoded amount.
#[rstest]
fn test_register_loaded_currencies_keeps_the_registered_definition() {
    let stale = Currency::new("USD", 8, 0, "Stale USD", CurrencyType::Crypto);
    let mut loaded: AHashMap<Ustr, Currency> = [(Ustr::from("USD"), stale)].into_iter().collect();

    crate::cache::database::register_loaded_currencies(&mut loaded).unwrap();

    assert_eq!(Currency::try_from_str("USD").unwrap().precision, 2);
    let kept = loaded[&Ustr::from("USD")];
    assert_eq!(kept.precision, 2, "the map takes the registered definition");
    assert_eq!(kept.currency_type, Currency::USD().currency_type);
}

/// The cached map holds the registered definition after a full load, whatever the adapter did.
#[rstest]
fn test_cache_all_keeps_the_registered_definition() {
    let code = "ZZQ10";
    let registered = Currency::new(code, 6, 0, code, CurrencyType::Crypto);
    Currency::register(registered, false).unwrap();
    let stored = Currency::new(code, 4, 0, code, CurrencyType::Crypto);

    let database = SnapshotBlobTestDatabase {
        currencies: [(Ustr::from(code), stored)].into_iter().collect(),
        ..Default::default()
    };

    let mut cache = Cache::default();
    cache.set_database(Box::new(database));

    futures::executor::block_on(cache.cache_all()).unwrap();

    let cached = cache.currency(&Ustr::from(code)).expect("cached");
    assert_eq!(
        cached.precision, 6,
        "the registry's definition wins over the stored one"
    );
}

/// A loaded currency reaches the global registry, so a payload denominated in it decodes.
///
/// The code is unregistered when loading begins; a built-in could not prove the order.
#[rstest]
fn test_cache_currencies_registers_an_unregistered_currency() {
    let code = "ZZQ9";
    assert!(
        Currency::try_from_str(code).is_none(),
        "the code must start unregistered"
    );
    let currency = Currency::new(code, 6, 0, code, CurrencyType::Crypto);

    let database = SnapshotBlobTestDatabase {
        currencies: [(Ustr::from(code), currency)].into_iter().collect(),
        ..Default::default()
    };

    let mut cache = Cache::default();
    cache.set_database(Box::new(database));

    futures::executor::block_on(cache.cache_currencies()).unwrap();

    let cached = cache.currency(&Ustr::from(code)).expect("cached");
    let registered = Currency::try_from_str(code).expect("registered");
    for restored in [cached, &registered] {
        assert_eq!(
            restored.precision, 6,
            "equality is by code; the fields must round-trip"
        );
        assert_eq!(restored.name.as_str(), code);
        assert_eq!(restored.currency_type, CurrencyType::Crypto);
    }

    assert_eq!(
        Money::from("1.5 ZZQ9"),
        Money::new(1.5, currency),
        "a dependent payload resolves the code through the registry"
    );
}

#[rstest]
fn test_cache_currencies_when_no_database(mut cache: Cache) {
    assert!(futures::executor::block_on(cache.cache_currencies()).is_ok());
}

#[rstest]
fn test_cache_instruments_when_no_database(mut cache: Cache) {
    assert!(futures::executor::block_on(cache.cache_instruments()).is_ok());
}

#[rstest]
fn test_currency_when_empty(cache: Cache) {
    let code = Ustr::from("AUD");
    let result = cache.currency(&code);

    assert!(result.is_none());
}

#[rstest]
fn test_try_currency_when_empty(cache: Cache) {
    let code = Ustr::from("AUD");
    let err = cache.try_currency(&code).unwrap_err();

    assert_eq!(err, CurrencyLookupError::not_found(code));
    assert_eq!(err.to_string(), format!("{CURRENCY_NOT_FOUND}: {code}"));
}

#[rstest]
fn test_currency_when_some(mut cache: Cache) {
    let currency = Currency::AUD();
    cache.add_currency(currency).unwrap();

    let result = cache.currency(&currency.code);
    assert_eq!(result, Some(&currency));
    assert_eq!(cache.currencies().collect::<Vec<_>>(), vec![&currency]);
}

#[rstest]
fn test_try_currency_when_some(mut cache: Cache) {
    let currency = Currency::AUD();
    cache.add_currency(currency).unwrap();

    let result = cache.try_currency(&currency.code).unwrap();
    assert_eq!(result, &currency);
}

#[rstest]
fn test_instrument_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.instrument(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_try_instrument_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let err = cache.try_instrument(&audusd_sim.id).unwrap_err();

    assert_eq!(err, InstrumentLookupError::not_found(audusd_sim.id));
    assert_eq!(
        err.to_string(),
        format!("{INSTRUMENT_NOT_FOUND}: {}", audusd_sim.id)
    );
}

#[rstest]
fn test_instrument_when_some(mut cache: Cache, audusd_sim: CurrencyPair) {
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    let result = cache.instrument(&audusd_sim.id);
    assert_eq!(result, Some(&InstrumentAny::CurrencyPair(audusd_sim)));
}

#[rstest]
fn test_try_instrument_when_some(mut cache: Cache, audusd_sim: CurrencyPair) {
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    let result = cache.try_instrument(&audusd_sim.id).unwrap();
    assert_eq!(result, &InstrumentAny::CurrencyPair(audusd_sim));
}

#[rstest]
fn test_instruments_when_empty(cache: Cache) {
    let esz1 = futures_contract_es(None, None);
    let result = cache.instruments(&esz1.id.venue, None);
    assert!(result.is_empty());
}

#[rstest]
fn test_instruments_when_some(mut cache: Cache) {
    let esz1 = futures_contract_es(None, None);
    cache
        .add_instrument(InstrumentAny::FuturesContract(esz1.clone()))
        .unwrap();

    let result1 = cache.instruments(&esz1.id.venue, None);
    let result2 = cache.instruments(&esz1.id.venue, Some(&esz1.underlying));
    assert_eq!(result1, vec![&InstrumentAny::FuturesContract(esz1.clone())]);
    assert_eq!(result2, vec![&InstrumentAny::FuturesContract(esz1.clone())]);
}

fn es_option_contract() -> OptionContract {
    OptionContract::builder()
        .instrument_id(InstrumentId::from("ESZ1 P4000.GLBX"))
        .raw_symbol(Symbol::from("ESZ1 P4000"))
        .asset_class(AssetClass::Index)
        .exchange(Ustr::from("XCME"))
        .underlying(Ustr::from("ES"))
        .option_kind(OptionKind::Put)
        .strike_price(Price::from("4000.00"))
        .quote_currency(Currency::USD())
        .settlement_currency(Currency::USD())
        .strike_currency(Currency::USD())
        .activation_ns(UnixNanos::default())
        .expiration_ns(UnixNanos::default())
        .price_precision(2)
        .price_increment(Price::from("0.01"))
        .multiplier(Quantity::from(1))
        .lot_size(Quantity::from(1))
        .maybe_info(None::<nautilus_core::Params>)
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap()
}

#[rstest]
fn test_instruments_by_parent_filters_by_class(mut cache: Cache) {
    let esz1 = futures_contract_es(None, None);
    let es_put = es_option_contract();
    cache
        .add_instrument(InstrumentAny::FuturesContract(esz1.clone()))
        .unwrap();
    cache
        .add_instrument(InstrumentAny::OptionContract(es_put.clone()))
        .unwrap();

    let futures =
        cache.instruments_by_parent(&esz1.id.venue, &Ustr::from("ES"), InstrumentClass::Future);
    assert_eq!(futures, vec![&InstrumentAny::FuturesContract(esz1.clone())]);

    let options =
        cache.instruments_by_parent(&esz1.id.venue, &Ustr::from("ES"), InstrumentClass::Option);
    assert_eq!(options, vec![&InstrumentAny::OptionContract(es_put)]);
}

#[rstest]
fn test_instruments_by_parent_when_empty(cache: Cache) {
    let result = cache.instruments_by_parent(
        &Venue::from("XCME"),
        &Ustr::from("ES"),
        InstrumentClass::Future,
    );
    assert!(result.is_empty());
}

#[rstest]
fn test_instruments_by_parent_filters_by_root(mut cache: Cache) {
    let esz1 = futures_contract_es(None, None);
    cache
        .add_instrument(InstrumentAny::FuturesContract(esz1.clone()))
        .unwrap();

    let other_root =
        cache.instruments_by_parent(&esz1.id.venue, &Ustr::from("CL"), InstrumentClass::Future);
    assert!(other_root.is_empty());
}

#[rstest]
fn test_cache_synthetics_formula_change_preserves_component_revision(mut cache: Cache) {
    let mut synthetic = SyntheticInstrument::default();
    let id = synthetic.id;
    cache.add_synthetic(synthetic.clone()).unwrap();
    let revision = cache.synthetics_revision();

    synthetic
        .change_formula("BTC.BINANCE - LTC.BINANCE")
        .unwrap();
    cache.add_synthetic(synthetic).unwrap();

    assert_eq!(cache.synthetics_revision(), revision);
    assert_eq!(
        cache.synthetic(&id).unwrap().formula,
        "BTC.BINANCE - LTC.BINANCE"
    );
}

#[rstest]
fn test_cache_synthetics_when_no_database(mut cache: Cache) {
    assert!(futures::executor::block_on(cache.cache_synthetics()).is_ok());
}

#[rstest]
fn test_synthetic_when_empty(cache: Cache) {
    let synth = SyntheticInstrument::default();
    let result = cache.synthetic(&synth.id);
    assert!(result.is_none());
}

#[rstest]
fn test_try_synthetic_when_empty(cache: Cache) {
    let synth = SyntheticInstrument::default();
    let err = cache.try_synthetic(&synth.id).unwrap_err();

    assert_eq!(err, SyntheticInstrumentLookupError::not_found(synth.id));
    assert_eq!(
        err.to_string(),
        format!("{SYNTHETIC_INSTRUMENT_NOT_FOUND}: {}", synth.id)
    );
}

#[rstest]
fn test_synthetic_when_some(mut cache: Cache) {
    let synth = SyntheticInstrument::default();
    cache.add_synthetic(synth.clone()).unwrap();
    let result = cache.synthetic(&synth.id);
    assert_eq!(result, Some(&synth));
}

#[rstest]
fn test_try_synthetic_when_some(mut cache: Cache) {
    let synth = SyntheticInstrument::default();
    cache.add_synthetic(synth.clone()).unwrap();

    let result = cache.try_synthetic(&synth.id).unwrap();

    assert_eq!(result, &synth);
}

#[rstest]
fn test_order_book_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.order_book(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_order_book_when_some(mut cache: Cache, audusd_sim: CurrencyPair) {
    let book = OrderBook::new(audusd_sim.id, BookType::L2_MBP);
    cache.add_order_book(book.clone()).unwrap();
    let result = cache.order_book(&audusd_sim.id);
    assert_eq!(result, Some(&book));
}

#[rstest]
fn test_try_order_book_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let err = cache.try_order_book(&audusd_sim.id).unwrap_err();

    assert_eq!(err, OrderBookLookupError::not_found(audusd_sim.id));
    assert_eq!(
        err.to_string(),
        format!("{ORDER_BOOK_NOT_FOUND}: {}", audusd_sim.id)
    );
}

#[rstest]
fn test_try_order_book_when_some(mut cache: Cache, audusd_sim: CurrencyPair) {
    let book = OrderBook::new(audusd_sim.id, BookType::L2_MBP);
    cache.add_order_book(book.clone()).unwrap();

    let result = cache.try_order_book(&audusd_sim.id).unwrap();

    assert_eq!(result, &book);
}

#[rstest]
fn test_own_order_book_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.own_order_book(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_own_order_book_when_some(mut cache: Cache, audusd_sim: CurrencyPair) {
    let book = OwnOrderBook::new(audusd_sim.id);
    cache.add_own_order_book(book.clone()).unwrap();
    let result = cache.own_order_book(&audusd_sim.id);
    assert_eq!(result, Some(&book));
}

#[rstest]
fn test_try_own_order_book_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let err = cache.try_own_order_book(&audusd_sim.id).unwrap_err();

    assert_eq!(err, OwnOrderBookLookupError::not_found(audusd_sim.id));
    assert_eq!(
        err.to_string(),
        format!("{OWN_ORDER_BOOK_NOT_FOUND}: {}", audusd_sim.id)
    );
}

#[rstest]
fn test_try_own_order_book_when_missing(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
) {
    cache
        .add_own_order_book(OwnOrderBook::new(gbpusd_sim.id))
        .unwrap();

    let err = cache.try_own_order_book(&audusd_sim.id).unwrap_err();

    assert_eq!(err, OwnOrderBookLookupError::not_found(audusd_sim.id));
}

#[rstest]
fn test_try_own_order_book_when_some(mut cache: Cache, audusd_sim: CurrencyPair) {
    let book = OwnOrderBook::new(audusd_sim.id);
    cache.add_own_order_book(book.clone()).unwrap();

    let result = cache.try_own_order_book(&audusd_sim.id).unwrap();

    assert_eq!(result, &book);
}

#[rstest]
fn test_order_book_mut_when_empty(mut cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.order_book_mut(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_order_book_mut_when_some(mut cache: Cache, audusd_sim: CurrencyPair) {
    let mut book = OrderBook::new(audusd_sim.id, BookType::L2_MBP);
    cache.add_order_book(book.clone()).unwrap();
    let result = cache.order_book_mut(&audusd_sim.id);
    assert_eq!(result, Some(&mut book));
}

#[cfg(feature = "defi")]
#[fixture]
fn test_pool() -> Pool {
    let chain = Arc::new(chains::ETHEREUM.clone());

    let dex = Dex::new(
        chains::ETHEREUM.clone(),
        DexType::UniswapV3,
        "0x1F98431c8aD98523631AE4a59f267346ea31F984",
        0,
        AmmType::CLAMM,
        "PoolCreated(address,address,uint24,int24,address)",
        "Swap(address,address,int256,int256,uint160,uint128,int24)",
        "Mint(address,address,int24,int24,uint128,uint256,uint256)",
        "Burn(address,int24,int24,uint128,uint256,uint256)",
        "Collect(address,address,int24,int24,uint128,uint128)",
    );

    let token0 = Token::new(
        chain.clone(),
        "0xA0b86a33E6441b936662bb6B5d1F8Fb0E2b57A5D"
            .parse()
            .unwrap(),
        "Wrapped Ether".to_string(),
        "WETH".to_string(),
        18,
    );

    let token1 = Token::new(
        chain.clone(),
        "0xdAC17F958D2ee523a2206206994597C13D831ec7"
            .parse()
            .unwrap(),
        "Tether USD".to_string(),
        "USDT".to_string(),
        6,
    );

    let pool_address = "0x11b815efB8f581194ae79006d24E0d814B7697F6"
        .parse()
        .unwrap();
    let pool_identifier: PoolIdentifier = "0x11b815efB8f581194ae79006d24E0d814B7697F6"
        .parse()
        .unwrap();

    Pool::new(
        chain,
        Arc::new(dex),
        pool_address,
        pool_identifier,
        12345678,
        token0,
        token1,
        Some(3000),
        Some(60),
        UnixNanos::from(1_234_567_890_000_000_000_u64),
    )
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_when_empty(cache: Cache, test_pool: Pool) {
    let instrument_id = test_pool.instrument_id;
    let result = cache.pool(&instrument_id);
    assert!(result.is_none());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_when_some(mut cache: Cache, test_pool: Pool) {
    let instrument_id = test_pool.instrument_id;
    cache.add_pool(test_pool.clone()).unwrap();
    let result = cache.pool(&instrument_id);
    assert_eq!(result, Some(&test_pool));
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_mut_when_empty(mut cache: Cache, test_pool: Pool) {
    let instrument_id = test_pool.instrument_id;
    let result = cache.pool_mut(&instrument_id);
    assert!(result.is_none());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_mut_when_some(mut cache: Cache, test_pool: Pool) {
    let instrument_id = test_pool.instrument_id;
    cache.add_pool(test_pool).unwrap();
    let result = cache.pool_mut(&instrument_id);

    assert!(result.is_some());

    if let Some(pool_ref) = result {
        assert_eq!(pool_ref.fee.unwrap(), 3000);
    }
}

#[cfg(feature = "defi")]
#[rstest]
fn test_add_pool(mut cache: Cache, test_pool: Pool) {
    let instrument_id = test_pool.instrument_id;

    cache.add_pool(test_pool.clone()).unwrap();

    let cached_pool = cache.pool(&instrument_id);
    assert!(cached_pool.is_some());
    assert_eq!(cached_pool.unwrap(), &test_pool);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_ids_when_empty(cache: Cache, test_pool: Pool) {
    let result = cache.pool_ids(Some(&test_pool.instrument_id.venue));
    assert!(result.is_empty());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_ids_when_some(mut cache: Cache, test_pool: Pool) {
    let venue = test_pool.instrument_id.venue;
    cache.add_pool(test_pool.clone()).unwrap();

    let result1 = cache.pool_ids(None);
    let result2 = cache.pool_ids(Some(&venue));
    assert_eq!(result1, vec![test_pool.instrument_id]);
    assert_eq!(result2, vec![test_pool.instrument_id]);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pools_when_empty(cache: Cache, test_pool: Pool) {
    let result = cache.pools(Some(&test_pool.instrument_id.venue));
    assert!(result.is_empty());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pools_when_some(mut cache: Cache, test_pool: Pool) {
    let venue = test_pool.instrument_id.venue;
    cache.add_pool(test_pool.clone()).unwrap();

    let result1 = cache.pools(None);
    let result2 = cache.pools(Some(&venue));
    assert_eq!(result1, vec![&test_pool]);
    assert_eq!(result2, vec![&test_pool]);
}

#[cfg(feature = "defi")]
#[fixture]
fn test_pool_profiler(test_pool: Pool) -> PoolProfiler {
    PoolProfiler::new(Arc::new(test_pool))
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_profiler_when_empty(cache: Cache, test_pool_profiler: PoolProfiler) {
    let instrument_id = test_pool_profiler.pool.instrument_id;
    let result = cache.pool_profiler(&instrument_id);
    assert!(result.is_none());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_profiler_when_some(mut cache: Cache, test_pool_profiler: PoolProfiler) {
    let instrument_id = test_pool_profiler.pool.instrument_id;
    cache.add_pool_profiler(test_pool_profiler).unwrap();
    let result = cache.pool_profiler(&instrument_id);
    assert!(result.is_some());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_profiler_mut_when_empty(mut cache: Cache, test_pool_profiler: PoolProfiler) {
    let instrument_id = test_pool_profiler.pool.instrument_id;
    let result = cache.pool_profiler_mut(&instrument_id);
    assert!(result.is_none());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_profiler_mut_when_some(mut cache: Cache, test_pool_profiler: PoolProfiler) {
    let instrument_id = test_pool_profiler.pool.instrument_id;
    cache.add_pool_profiler(test_pool_profiler).unwrap();
    let result = cache.pool_profiler_mut(&instrument_id);
    assert!(result.is_some());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_add_pool_profiler(mut cache: Cache, test_pool_profiler: PoolProfiler) {
    let instrument_id = test_pool_profiler.pool.instrument_id;

    cache.add_pool_profiler(test_pool_profiler).unwrap();

    let cached_profiler = cache.pool_profiler(&instrument_id);
    assert!(cached_profiler.is_some());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_profiler_ids_when_empty(cache: Cache, test_pool_profiler: PoolProfiler) {
    let result = cache.pool_profiler_ids(Some(&test_pool_profiler.pool.instrument_id.venue));
    assert!(result.is_empty());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_profiler_ids_when_some(mut cache: Cache, test_pool_profiler: PoolProfiler) {
    let venue = test_pool_profiler.pool.instrument_id.venue;
    cache.add_pool_profiler(test_pool_profiler.clone()).unwrap();

    let result1 = cache.pool_profiler_ids(None);
    let result2 = cache.pool_profiler_ids(Some(&venue));
    assert_eq!(result1, vec![test_pool_profiler.pool.instrument_id]);
    assert_eq!(result2, vec![test_pool_profiler.pool.instrument_id]);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_profilers_when_empty(cache: Cache, test_pool_profiler: PoolProfiler) {
    let result = cache.pool_profilers(Some(&test_pool_profiler.pool.instrument_id.venue));
    assert!(result.is_empty());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_profilers_when_some(mut cache: Cache, test_pool_profiler: PoolProfiler) {
    let venue = test_pool_profiler.pool.instrument_id.venue;
    cache.add_pool_profiler(test_pool_profiler).unwrap();

    let result1 = cache.pool_profilers(None);
    let result2 = cache.pool_profilers(Some(&venue));
    assert_eq!(result1.len(), 1);
    assert_eq!(result2.len(), 1);
}

#[rstest]
#[case(PriceType::Bid)]
#[case(PriceType::Ask)]
#[case(PriceType::Mid)]
#[case(PriceType::Last)]
#[case(PriceType::Mark)]
fn test_price_when_empty(cache: Cache, audusd_sim: CurrencyPair, #[case] price_type: PriceType) {
    let result = cache.price(&audusd_sim.id, price_type);
    assert!(result.is_none());
}

#[rstest]
fn test_index_price_lookup_is_independent_of_bar_closes(mut cache: Cache) {
    let minute = BarType::from("AUD/USD.SIM-1-MINUTE-INDEX-EXTERNAL");
    let hour = BarType::from("AUD/USD.SIM-1-HOUR-INDEX-EXTERNAL");
    let id = minute.instrument_id();
    let minute_bar = bar(minute, 4.into(), "1.00010");
    let hour_bar = bar(hour, 4.into(), "1.00020");
    cache.add_bars(&[minute_bar, hour_bar]).unwrap();
    assert_eq!(cache.price(&id, PriceType::Index), None);

    let update = IndexPriceUpdate::new(id, Price::from("1.00030"), 5.into(), 6.into());
    cache.add_index_price(update).unwrap();
    let late = bar(minute, 3.into(), "1.00040");
    cache.add_bar_historical(late).unwrap();

    assert_eq!(cache.bars(&minute), Some(vec![minute_bar, late]));
    assert_eq!(cache.bars(&hour), Some(vec![hour_bar]));
    assert_eq!(cache.index_price(&id), Some(&update));
    assert_eq!(cache.price(&id, PriceType::Index), Some(update.value));
}

#[rstest]
#[case(PriceType::Bid, "1.00001")]
#[case(PriceType::Ask, "1.00003")]
#[case(PriceType::Last, "1.00002")]
#[case(PriceType::Mark, "1.00000")]
fn test_price_when_some(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] price_type: PriceType,
    #[case] expected: &str,
) {
    let quote = QuoteTick::new(
        audusd_sim.id,
        Price::from("1.00001"),
        Price::from("1.00003"),
        Quantity::from(100_000),
        Quantity::from(100_000),
        UnixNanos::from(5),
        UnixNanos::from(10),
    );

    let trade = TradeTick::new(
        audusd_sim.id,
        Price::from("1.00002"),
        Quantity::from(100_000),
        AggressorSide::Buy,
        TradeId::new("TR-1"),
        UnixNanos::from(5),
        UnixNanos::from(10),
    );

    let mark_price = MarkPriceUpdate::new(
        audusd_sim.id,
        Price::from("1.00000"),
        UnixNanos::from(5),
        UnixNanos::from(10),
    );

    cache.add_quote(quote).unwrap();
    cache.add_trade(trade).unwrap();
    cache.add_mark_price(mark_price).unwrap();

    let result = cache.price(&audusd_sim.id, price_type);

    assert_eq!(result, Some(Price::from(expected)));
}

#[rstest]
fn test_price_mid_uses_exact_decimal_midpoint(mut cache: Cache, audusd_sim: CurrencyPair) {
    let quote = QuoteTick::new(
        audusd_sim.id,
        Price::from("1.00000"),
        Price::from("1.00003"),
        Quantity::from(100_000),
        Quantity::from(100_000),
        UnixNanos::from(5),
        UnixNanos::from(10),
    );

    cache.add_quote(quote).unwrap();

    let result = cache.price(&audusd_sim.id, PriceType::Mid).unwrap();

    assert_eq!(result, Price::from("1.000015"));
    assert_eq!(result.as_decimal(), dec!(1.000015));
    assert_eq!(result.precision, 6);
}

#[rstest]
fn test_price_mid_at_precision_ceiling(mut cache: Cache, audusd_sim: CurrencyPair) {
    #[cfg(feature = "defi")]
    let ceiling = WEI_PRECISION;
    #[cfg(not(feature = "defi"))]
    let ceiling = FIXED_PRECISION;

    for (bid_raw, ask_raw, expected_raw) in [
        (0, 1, 0),
        (1, 2, 2),
        (-1, 0, 0),
        (-2, -1, -2),
        (-3, -2, -2),
        (0, 2, 1),
    ] {
        assert_mid_raw(
            &mut cache,
            audusd_sim.id,
            bid_raw,
            ask_raw,
            ceiling,
            Some((expected_raw, ceiling)),
        );
    }

    let max = Price::max(ceiling).raw();
    assert_mid_raw(
        &mut cache,
        audusd_sim.id,
        max - 2,
        max,
        ceiling,
        Some((max - 1, ceiling)),
    );
}

#[rstest]
#[case(0, 1)]
#[case(1, 2)]
#[case(-1, 0)]
#[case(-2, -1)]
#[case(-3, -2)]
#[case(0, 2)]
fn test_price_mid_matches_decimal(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] bid_raw: PriceRaw,
    #[case] ask_raw: PriceRaw,
) {
    #[cfg(feature = "defi")]
    let ceiling = WEI_PRECISION;
    #[cfg(not(feature = "defi"))]
    let ceiling = FIXED_PRECISION;
    for precision in [FIXED_PRECISION - 1, FIXED_PRECISION, ceiling] {
        let mut bid = Price::from_raw(bid_raw, precision.max(FIXED_PRECISION));
        let mut ask = Price::from_raw(ask_raw, precision.max(FIXED_PRECISION));
        bid.precision = precision;
        ask.precision = precision;
        let expected_precision = if precision < ceiling && precision != MAX_FLOAT_PRECISION {
            precision + 1
        } else {
            precision
        };

        let midpoint = (bid.as_decimal() + ask.as_decimal()) / dec!(2);
        let expected = Price::from_decimal_dp(midpoint, expected_precision).unwrap();
        assert_mid_raw(
            &mut cache,
            audusd_sim.id,
            bid_raw,
            ask_raw,
            precision,
            Some((expected.raw(), expected.precision)),
        );
    }
}

fn assert_mid_raw(
    cache: &mut Cache,
    instrument_id: InstrumentId,
    bid_raw: PriceRaw,
    ask_raw: PriceRaw,
    precision: u8,
    expected: Option<(PriceRaw, u8)>,
) {
    let mut bid = Price::from_raw(bid_raw, precision.max(FIXED_PRECISION));
    let mut ask = Price::from_raw(ask_raw, precision.max(FIXED_PRECISION));
    bid.precision = precision;
    ask.precision = precision;

    let quote = QuoteTick::new(
        instrument_id,
        bid,
        ask,
        Quantity::from(1),
        Quantity::from(1),
        UnixNanos::from(5),
        UnixNanos::from(10),
    );

    cache.add_quote(quote).unwrap();

    // `Price` equality is numeric across precisions, so compare raw and precision directly
    let result = cache.price(&instrument_id, PriceType::Mid);
    assert_eq!(result.map(|price| (price.raw(), price.precision)), expected);
}

#[rstest]
fn test_price_mid_truncates_noncanonical_raw(mut cache: Cache, audusd_sim: CurrencyPair) {
    let precision = FIXED_PRECISION - 2;
    assert_mid_raw(
        &mut cache,
        audusd_sim.id,
        101,
        299,
        precision,
        Some((150, precision + 1)),
    );
    assert_mid_raw(
        &mut cache,
        audusd_sim.id,
        100,
        200,
        precision,
        Some((150, precision + 1)),
    );
    assert_mid_raw(
        &mut cache,
        audusd_sim.id,
        -101,
        -299,
        precision,
        Some((-150, precision + 1)),
    );
}

#[rstest]
fn test_price_mid_rejects_sentinel(mut cache: Cache, audusd_sim: CurrencyPair) {
    use nautilus_model::types::price::{ERROR_PRICE, PRICE_ERROR, PRICE_UNDEF};

    for (bid, ask) in [
        (Price::from_raw(PRICE_ERROR, 0), Price::from_raw(0, 0)),
        (Price::from_raw(PRICE_UNDEF, 0), Price::from_raw(0, 0)),
        (Price::from_raw(0, 0), Price::from_raw(PRICE_ERROR, 0)),
        (Price::from_raw(0, 0), Price::from_raw(PRICE_UNDEF, 0)),
        (ERROR_PRICE, ERROR_PRICE),
    ] {
        let quote = QuoteTick::new(
            audusd_sim.id,
            bid,
            ask,
            Quantity::from(1),
            Quantity::from(1),
            UnixNanos::from(5),
            UnixNanos::from(10),
        );

        cache.add_quote(quote).unwrap();
        assert_eq!(cache.price(&audusd_sim.id, PriceType::Mid), None);
    }
}

#[cfg(feature = "defi")]
#[rstest]
fn test_price_mid_defi_precisions(mut cache: Cache, audusd_sim: CurrencyPair) {
    let precision = FIXED_PRECISION + 1;
    let max = Price::max(precision).raw();
    assert_mid_raw(
        &mut cache,
        audusd_sim.id,
        0,
        1,
        precision,
        Some((5, precision + 1)),
    );
    assert_mid_raw(
        &mut cache,
        audusd_sim.id,
        0,
        2,
        precision,
        Some((10, precision + 1)),
    );
    assert_mid_raw(
        &mut cache,
        audusd_sim.id,
        max / 10,
        max / 10,
        precision,
        Some((max, precision + 1)),
    );

    for precision in [FIXED_PRECISION, FIXED_PRECISION + 1] {
        let max = Price::max(precision).raw();
        assert_mid_raw(
            &mut cache,
            audusd_sim.id,
            max - 2,
            max,
            precision,
            Some((max - 1, precision)),
        );
        assert_eq!(max % 10, 0);

        for (bid_raw, ask_raw, expected_raw) in [
            (max - 1, max, max),
            (max - 2, max - 1, max - 2),
            (-max, -max + 1, -max),
            (-max + 1, -max + 2, -max + 2),
            (-max, -max + 2, -max + 1),
        ] {
            assert_mid_raw(
                &mut cache,
                audusd_sim.id,
                bid_raw,
                ask_raw,
                precision,
                Some((expected_raw, precision)),
            );
        }

        assert_mid_raw(
            &mut cache,
            audusd_sim.id,
            max / 10,
            max / 10 + 1,
            precision,
            Some((max / 10, precision)),
        );
    }
}

#[rstest]
fn test_price_mid_large_high_precision_raw(mut cache: Cache, audusd_sim: CurrencyPair) {
    // The midpoint exceeds the `Decimal` mantissa; only a 128-bit `PriceRaw` can hold these
    #[allow(
        clippy::useless_conversion,
        reason = "PriceRaw is i64 or i128 depending on nautilus-model's high-precision feature"
    )]
    let Some(raw) = PriceRaw::try_from(80_000_000_000_000_000_000_000_000_000_i128).ok() else {
        return;
    };

    let precision = FIXED_PRECISION - 1;
    assert_mid_raw(
        &mut cache,
        audusd_sim.id,
        raw,
        raw + 10,
        precision,
        Some((raw + 5, precision + 1)),
    );
}

#[rstest]
fn test_quote_tick_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.quote(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_quote_tick_when_some(mut cache: Cache) {
    let quote = QuoteTick::default();
    cache.add_quote(quote).unwrap();
    let result = cache.quote(&quote.instrument_id);
    assert_eq!(result, Some(&quote));
}

#[rstest]
fn test_quotes_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.quotes(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_quotes_when_some(mut cache: Cache) {
    let quotes = vec![
        QuoteTick::default(),
        QuoteTick::default(),
        QuoteTick::default(),
    ];
    cache.add_quotes(&quotes).unwrap();
    let result = cache.quotes(&quotes[0].instrument_id);
    assert_eq!(result, Some(quotes));
}

#[rstest]
fn test_trade_tick_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.trade(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_trade_tick_when_some(mut cache: Cache) {
    let trade = TradeTick::default();
    cache.add_trade(trade).unwrap();
    let result = cache.trade(&trade.instrument_id);
    assert_eq!(result, Some(&trade));
}

#[rstest]
fn test_trades_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.trades(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_trades_when_some(mut cache: Cache) {
    let trades = vec![
        TradeTick::default(),
        TradeTick::default(),
        TradeTick::default(),
    ];
    cache.add_trades(&trades).unwrap();
    let result = cache.trades(&trades[0].instrument_id);
    assert_eq!(result, Some(trades));
}

#[rstest]
fn test_mark_price_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.mark_price(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_mark_prices_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.mark_prices(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_index_price_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.index_price(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_index_prices_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.index_prices(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_funding_rate_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    let result = cache.funding_rate(&audusd_sim.id);
    assert!(result.is_none());
}

#[rstest]
fn test_add_funding_rate(mut cache: Cache, audusd_sim: CurrencyPair) {
    let funding_rate = FundingRateUpdate::new(
        audusd_sim.id,
        "0.0001".parse().unwrap(),
        None,
        None,
        UnixNanos::from(5),
        UnixNanos::from(10),
    );

    cache.add_funding_rate(funding_rate).unwrap();

    let result = cache.funding_rate(&audusd_sim.id);
    assert_eq!(result, Some(&funding_rate));
}

#[rstest]
fn test_add_funding_rate_updates_existing(mut cache: Cache, audusd_sim: CurrencyPair) {
    let funding_rate1 = FundingRateUpdate::new(
        audusd_sim.id,
        "0.0001".parse().unwrap(),
        None,
        None,
        UnixNanos::from(5),
        UnixNanos::from(10),
    );

    let funding_rate2 = FundingRateUpdate::new(
        audusd_sim.id,
        "0.0002".parse().unwrap(),
        None,
        None,
        UnixNanos::from(15),
        UnixNanos::from(20),
    );

    cache.add_funding_rate(funding_rate1).unwrap();
    cache.add_funding_rate(funding_rate2).unwrap();

    let result = cache.funding_rate(&audusd_sim.id);
    assert_eq!(result, Some(&funding_rate2));
}

#[rstest]
fn test_instrument_status_when_empty(cache: Cache, audusd_sim: CurrencyPair) {
    assert!(cache.instrument_status(&audusd_sim.id).is_none());
    assert!(cache.instrument_statuses(&audusd_sim.id).is_none());
}

#[rstest]
fn test_add_instrument_status(mut cache: Cache, audusd_sim: CurrencyPair) {
    let status = InstrumentStatus::new(
        audusd_sim.id,
        MarketStatusAction::Trading,
        UnixNanos::from(5),
        UnixNanos::from(10),
        None,
        None,
        Some(true),
        Some(true),
        None,
    );

    cache.add_instrument_status(status).unwrap();

    assert_eq!(cache.instrument_status(&audusd_sim.id), Some(&status));
    assert_eq!(
        cache.instrument_statuses(&audusd_sim.id),
        Some(vec![status])
    );
}

#[rstest]
fn test_add_instrument_status_keeps_time_series(mut cache: Cache, audusd_sim: CurrencyPair) {
    let status1 = InstrumentStatus::new(
        audusd_sim.id,
        MarketStatusAction::PreOpen,
        UnixNanos::from(5),
        UnixNanos::from(10),
        None,
        None,
        Some(false),
        Some(false),
        None,
    );

    let status2 = InstrumentStatus::new(
        audusd_sim.id,
        MarketStatusAction::Trading,
        UnixNanos::from(15),
        UnixNanos::from(20),
        None,
        None,
        Some(true),
        Some(true),
        None,
    );

    cache.add_instrument_status(status1).unwrap();
    cache.add_instrument_status(status2).unwrap();

    // Latest status first (push_front semantics)
    assert_eq!(cache.instrument_status(&audusd_sim.id), Some(&status2));
    assert_eq!(
        cache.instrument_statuses(&audusd_sim.id),
        Some(vec![status2, status1]),
    );
}

#[rstest]
fn test_add_instrument_close_replaces_existing(mut cache: Cache) {
    let instrument_id = InstrumentId::from("BINARY-1.POLYMARKET");
    let first = instrument_close_with_ts(instrument_id, 10);

    let replacement = InstrumentClose::new(
        instrument_id,
        Price::from("0.00000"),
        InstrumentCloseType::EndOfSession,
        UnixNanos::from(20),
        UnixNanos::from(21),
    );

    cache.add_instrument_close(first).unwrap();
    cache.add_instrument_close(replacement).unwrap();

    assert_eq!(cache.instrument_close(&instrument_id), Some(&replacement));
    assert_eq!(cache.instrument_close_ids(), vec![&instrument_id]);
    assert!(cache.has_instrument_close(&instrument_id));
}

#[rstest]
fn test_reset_clears_instrument_close(mut cache: Cache) {
    let close = instrument_close_with_ts(InstrumentId::from("BINARY-1.POLYMARKET"), 10);
    cache.add_instrument_close(close).unwrap();

    cache.reset();

    assert!(!cache.has_instrument_close(&close.instrument_id));
}

#[rstest]
fn test_bar_when_empty(cache: Cache) {
    let bar = Bar::default();
    let result = cache.bar(&bar.bar_type);
    assert!(result.is_none());
}

#[rstest]
fn test_bar_when_some(mut cache: Cache) {
    let bar = Bar::default();
    cache.add_bar(bar).unwrap();
    let result = cache.bar(&bar.bar_type);
    assert_eq!(result, Some(&bar));
}

#[rstest]
fn test_bars_when_empty(cache: Cache) {
    let bar = Bar::default();
    let result = cache.bars(&bar.bar_type);
    assert!(result.is_none());
}

#[rstest]
fn test_bars_when_some(mut cache: Cache) {
    let bar_type = BarType::from("AUDUSD.SIM-1-MINUTE-LAST-EXTERNAL");
    let bars = vec![
        bar(bar_type, UnixNanos::from(1), "1.00001"),
        bar(bar_type, UnixNanos::from(2), "1.00002"),
        bar(bar_type, UnixNanos::from(3), "1.00003"),
    ];
    cache.add_bars(&bars).unwrap();
    let result = cache.bars(&bar_type);
    // newest first
    assert_eq!(result, Some(bars.into_iter().rev().collect()));
}

fn cache_with_data_capacity(data_capacity: usize, bar_capacity: usize) -> Cache {
    let config = CacheConfig::builder()
        .data_capacity(data_capacity)
        .bar_capacity(bar_capacity)
        .build()
        .unwrap();

    Cache::new(Some(config), None)
}

fn quote_tick_with_ts(ts_event: u64) -> QuoteTick {
    QuoteTick {
        ts_event: UnixNanos::from(ts_event),
        ts_init: UnixNanos::from(ts_event),
        ..Default::default()
    }
}

fn trade_tick_with_ts(ts_event: u64) -> TradeTick {
    TradeTick {
        ts_event: UnixNanos::from(ts_event),
        ts_init: UnixNanos::from(ts_event),
        ..Default::default()
    }
}

fn bar_with_ts(ts_event: u64) -> Bar {
    Bar {
        ts_event: UnixNanos::from(ts_event),
        ts_init: UnixNanos::from(ts_event),
        ..Default::default()
    }
}

fn mark_price_with_ts(instrument_id: InstrumentId, ts_event: u64) -> MarkPriceUpdate {
    MarkPriceUpdate::new(
        instrument_id,
        Price::from("1.00000"),
        UnixNanos::from(ts_event),
        UnixNanos::from(ts_event),
    )
}

fn index_price_with_ts(instrument_id: InstrumentId, ts_event: u64) -> IndexPriceUpdate {
    IndexPriceUpdate::new(
        instrument_id,
        Price::from("1.00000"),
        UnixNanos::from(ts_event),
        UnixNanos::from(ts_event),
    )
}

fn funding_rate_with_ts(instrument_id: InstrumentId, ts_event: u64) -> FundingRateUpdate {
    FundingRateUpdate::new(
        instrument_id,
        "0.0001".parse().unwrap(),
        None,
        None,
        UnixNanos::from(ts_event),
        UnixNanos::from(ts_event),
    )
}

fn instrument_status_with_ts(instrument_id: InstrumentId, ts_event: u64) -> InstrumentStatus {
    InstrumentStatus::new(
        instrument_id,
        MarketStatusAction::Trading,
        UnixNanos::from(ts_event),
        UnixNanos::from(ts_event),
        None,
        None,
        Some(true),
        Some(true),
        None,
    )
}

fn instrument_close_with_ts(instrument_id: InstrumentId, ts_event: u64) -> InstrumentClose {
    InstrumentClose::new(
        instrument_id,
        Price::from("1.00000"),
        InstrumentCloseType::ContractExpired,
        UnixNanos::from(ts_event),
        UnixNanos::from(ts_event),
    )
}

#[rstest]
fn test_cache_api_market_data_history_introspection() {
    let mut cache = cache_with_data_capacity(3, 10);
    let instrument_id = InstrumentId::from("AUDUSD.SIM");
    let mark_price = mark_price_with_ts(instrument_id, 1);
    let index_price = index_price_with_ts(instrument_id, 2);
    let funding_rate = funding_rate_with_ts(instrument_id, 3);
    let instrument_status = instrument_status_with_ts(instrument_id, 4);
    let instrument_close = instrument_close_with_ts(instrument_id, 5);

    cache.add_mark_price(mark_price).unwrap();
    cache.add_index_price(index_price).unwrap();
    cache.add_funding_rate(funding_rate).unwrap();
    cache.add_instrument_status(instrument_status).unwrap();
    cache.add_instrument_close(instrument_close).unwrap();

    let cell = RefCell::new(cache);
    let api = CacheApi::new(&cell);

    assert_eq!(api.mark_price_count(&instrument_id), 1);
    assert_eq!(api.index_price_count(&instrument_id), 1);
    assert_eq!(api.funding_rate_count(&instrument_id), 1);
    assert_eq!(api.instrument_status_count(&instrument_id), 1);
    assert!(api.has_mark_prices(&instrument_id));
    assert!(api.has_index_prices(&instrument_id));
    assert!(api.has_funding_rates(&instrument_id));
    assert!(api.has_instrument_statuses(&instrument_id));
    assert!(api.has_instrument_close(&instrument_id));
    assert_eq!(api.instrument_close(&instrument_id), Some(instrument_close));
    assert_eq!(api.funding_rates(&instrument_id), Some(vec![funding_rate]));
}

#[rstest]
fn test_add_quotes_enforces_data_capacity() {
    let mut cache = cache_with_data_capacity(3, 10);
    let instrument_id = QuoteTick::default().instrument_id;
    let quotes = (0..5).map(quote_tick_with_ts).collect::<Vec<_>>();

    cache.add_quotes(&quotes).unwrap();

    let cached = cache.quotes(&instrument_id).unwrap();
    let ts_events = cached
        .iter()
        .map(|quote| quote.ts_event.as_u64())
        .collect::<Vec<_>>();

    assert_eq!(cache.quote_count(&instrument_id), 3);
    assert_eq!(ts_events, vec![4, 3, 2]);
}

#[rstest]
fn test_add_quotes_indexes_each_instrument() {
    let mut cache = cache_with_data_capacity(2, 10);
    let a = InstrumentId::from("AUDUSD.SIM");
    let b = InstrumentId::from("EURUSD.SIM");

    let quotes = [
        QuoteTick {
            instrument_id: a,
            ..quote_tick_with_ts(1)
        },
        QuoteTick {
            instrument_id: b,
            ..quote_tick_with_ts(2)
        },
        QuoteTick {
            instrument_id: a,
            ..quote_tick_with_ts(3)
        },
        QuoteTick {
            instrument_id: a,
            ..quote_tick_with_ts(4)
        },
    ];

    cache.add_quotes(&quotes).unwrap();

    assert_eq!(cache.quotes(&a), Some(vec![quotes[3], quotes[2]]));
    assert_eq!(cache.quotes(&b), Some(vec![quotes[1]]));
    assert_eq!(cache.quote(&a), Some(&quotes[3]));
    assert_eq!(cache.quote(&b), Some(&quotes[1]));
}

#[rstest]
fn test_add_trades_enforces_data_capacity() {
    let mut cache = cache_with_data_capacity(3, 10);
    let instrument_id = TradeTick::default().instrument_id;
    let trades = (0..5).map(trade_tick_with_ts).collect::<Vec<_>>();

    cache.add_trades(&trades).unwrap();

    let cached = cache.trades(&instrument_id).unwrap();
    let ts_events = cached
        .iter()
        .map(|trade| trade.ts_event.as_u64())
        .collect::<Vec<_>>();

    assert_eq!(cache.trade_count(&instrument_id), 3);
    assert_eq!(ts_events, vec![4, 3, 2]);
}

#[rstest]
fn test_add_trades_indexes_each_instrument() {
    let mut cache = cache_with_data_capacity(2, 10);
    let a = InstrumentId::from("AUDUSD.SIM");
    let b = InstrumentId::from("EURUSD.SIM");

    let trades = [
        TradeTick {
            instrument_id: a,
            ..trade_tick_with_ts(1)
        },
        TradeTick {
            instrument_id: b,
            ..trade_tick_with_ts(2)
        },
        TradeTick {
            instrument_id: a,
            ..trade_tick_with_ts(3)
        },
        TradeTick {
            instrument_id: a,
            ..trade_tick_with_ts(4)
        },
    ];

    cache.add_trades(&trades).unwrap();

    assert_eq!(cache.trades(&a), Some(vec![trades[3], trades[2]]));
    assert_eq!(cache.trades(&b), Some(vec![trades[1]]));
    assert_eq!(cache.trade(&a), Some(&trades[3]));
    assert_eq!(cache.trade(&b), Some(&trades[1]));
}

#[rstest]
fn test_add_bars_enforces_bar_capacity() {
    let mut cache = cache_with_data_capacity(10, 3);
    let bar_type = Bar::default().bar_type;
    let bars = (0..5).map(bar_with_ts).collect::<Vec<_>>();

    cache.add_bars(&bars).unwrap();

    let cached = cache.bars(&bar_type).unwrap();
    let ts_events = cached
        .iter()
        .map(|bar| bar.ts_event.as_u64())
        .collect::<Vec<_>>();

    assert_eq!(cache.bar_count(&bar_type), 3);
    assert_eq!(ts_events, vec![4, 3, 2]);
}

#[rstest]
fn test_add_bars_indexes_each_bar_type() {
    let mut cache = cache_with_data_capacity(10, 2);
    let a = BarType::from("AUDUSD.SIM-1-MINUTE-LAST-EXTERNAL");
    let b = BarType::from("EURUSD.SIM-1-MINUTE-LAST-EXTERNAL");

    let bars = [
        Bar {
            bar_type: a,
            ..bar_with_ts(1)
        },
        Bar {
            bar_type: b,
            ..bar_with_ts(5)
        },
        Bar {
            bar_type: a,
            ..bar_with_ts(3)
        },
        Bar {
            bar_type: a,
            ..bar_with_ts(4)
        },
    ];

    cache.add_bars(&bars).unwrap();

    assert_eq!(cache.bars(&a), Some(vec![bars[3], bars[2]]));
    assert_eq!(cache.bars(&b), Some(vec![bars[1]]));
}

#[rstest]
fn test_add_mark_prices_enforces_data_capacity() {
    let mut cache = cache_with_data_capacity(3, 10);
    let instrument_id = InstrumentId::from("AUDUSD.SIM");

    for ts_event in 0..5 {
        cache
            .add_mark_price(mark_price_with_ts(instrument_id, ts_event))
            .unwrap();
    }

    let cached = cache.mark_prices(&instrument_id).unwrap();
    let ts_events = cached
        .iter()
        .map(|mark_price| mark_price.ts_event.as_u64())
        .collect::<Vec<_>>();

    assert_eq!(cached.len(), 3);
    assert_eq!(cache.mark_price_count(&instrument_id), 3);
    assert!(cache.has_mark_prices(&instrument_id));
    assert_eq!(ts_events, vec![4, 3, 2]);
}

#[rstest]
fn test_add_index_prices_enforces_data_capacity() {
    let mut cache = cache_with_data_capacity(3, 10);
    let instrument_id = InstrumentId::from("AUDUSD.SIM");

    for ts_event in 0..5 {
        cache
            .add_index_price(index_price_with_ts(instrument_id, ts_event))
            .unwrap();
    }

    let cached = cache.index_prices(&instrument_id).unwrap();
    let ts_events = cached
        .iter()
        .map(|index_price| index_price.ts_event.as_u64())
        .collect::<Vec<_>>();

    assert_eq!(cached.len(), 3);
    assert_eq!(cache.index_price_count(&instrument_id), 3);
    assert!(cache.has_index_prices(&instrument_id));
    assert_eq!(ts_events, vec![4, 3, 2]);
}

#[rstest]
fn test_add_funding_rates_enforces_data_capacity() {
    let mut cache = cache_with_data_capacity(3, 10);
    let instrument_id = InstrumentId::from("AUDUSD.SIM");
    let funding_rates = (0..5)
        .map(|ts_event| funding_rate_with_ts(instrument_id, ts_event))
        .collect::<Vec<_>>();

    cache.add_funding_rates(&funding_rates).unwrap();

    let cached = cache.funding_rates(&instrument_id).unwrap();
    let ts_events = cached
        .iter()
        .map(|funding_rate| funding_rate.ts_event.as_u64())
        .collect::<Vec<_>>();

    assert_eq!(cached.len(), 3);
    assert_eq!(cache.funding_rate_count(&instrument_id), 3);
    assert!(cache.has_funding_rates(&instrument_id));
    assert_eq!(ts_events, vec![4, 3, 2]);
}

#[rstest]
fn test_add_funding_rates_indexes_each_instrument() {
    let mut cache = cache_with_data_capacity(2, 10);
    let a = InstrumentId::from("AUDUSD.SIM");
    let b = InstrumentId::from("EURUSD.SIM");

    let rates = [
        funding_rate_with_ts(a, 1),
        funding_rate_with_ts(b, 2),
        funding_rate_with_ts(a, 3),
        funding_rate_with_ts(a, 4),
    ];

    cache.add_funding_rates(&rates).unwrap();

    let cached_a = cache.funding_rates(&a).unwrap();
    let cached_b = cache.funding_rates(&b).unwrap();
    assert_eq!(cached_a, vec![rates[3], rates[2]]);
    assert_eq!(cached_b, vec![rates[1]]);
    assert_eq!(
        cached_a
            .iter()
            .map(|rate| (rate.ts_event.as_u64(), rate.ts_init.as_u64()))
            .collect::<Vec<_>>(),
        vec![(4, 4), (3, 3)]
    );
    assert_eq!(
        cached_b
            .iter()
            .map(|rate| (rate.ts_event.as_u64(), rate.ts_init.as_u64()))
            .collect::<Vec<_>>(),
        vec![(2, 2)]
    );
}

#[rstest]
fn test_price_updates_at_index_most_recent_first(mut cache: Cache) {
    let instrument_id = InstrumentId::from("AUDUSD.SIM");

    for ts_event in 0..2 {
        cache
            .add_mark_price(mark_price_with_ts(instrument_id, ts_event))
            .unwrap();
        cache
            .add_index_price(index_price_with_ts(instrument_id, ts_event))
            .unwrap();
        cache
            .add_funding_rate(funding_rate_with_ts(instrument_id, ts_event))
            .unwrap();
    }

    for (index, ts_event) in [(0, 1), (1, 0)] {
        let ts_event = UnixNanos::from(ts_event);
        assert_eq!(
            cache
                .mark_price_at_index(&instrument_id, index)
                .map(|update| update.ts_event),
            Some(ts_event)
        );
        assert_eq!(
            cache
                .index_price_at_index(&instrument_id, index)
                .map(|update| update.ts_event),
            Some(ts_event)
        );
        assert_eq!(
            cache
                .funding_rate_at_index(&instrument_id, index)
                .map(|update| update.ts_event),
            Some(ts_event)
        );
    }

    assert_eq!(cache.mark_price_at_index(&instrument_id, 2), None);
    assert_eq!(cache.index_price_at_index(&instrument_id, 2), None);
    assert_eq!(cache.funding_rate_at_index(&instrument_id, 2), None);
}

#[rstest]
fn test_add_instrument_statuses_enforces_data_capacity() {
    let mut cache = cache_with_data_capacity(3, 10);
    let instrument_id = InstrumentId::from("AUDUSD.SIM");
    let statuses = [20, 5, 12, 30, 7].map(|ts| instrument_status_with_ts(instrument_id, ts));
    for status in statuses {
        cache.add_instrument_status(status).unwrap();
    }

    let expected = [statuses[4], statuses[3], statuses[2]];
    assert_eq!(cache.config().data_capacity, 3);
    assert_eq!(cache.config().bar_capacity, 10);
    assert_eq!(
        cache.instrument_statuses(&instrument_id),
        Some(expected.to_vec())
    );
    assert_eq!(cache.instrument_status_count(&instrument_id), 3);
    assert!(cache.has_instrument_statuses(&instrument_id));
    assert_eq!(cache.instrument_status(&instrument_id), Some(&expected[0]));

    for (index, status) in expected.iter().enumerate() {
        assert_eq!(
            cache.instrument_status_at_index(&instrument_id, index),
            Some(status)
        );
    }

    assert_eq!(cache.instrument_status_at_index(&instrument_id, 3), None);
    assert_eq!(
        cache.instrument_status_at_index(&InstrumentId::from("MISSING.SIM"), 0),
        None
    );
}

#[rstest]
fn test_market_data_instrument_ids_include_undefined_instruments(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let status_id = InstrumentId::from("STATUS.SIM");
    let book_id = InstrumentId::from("BOOK.SIM");
    let own_book_id = InstrumentId::from("OWN-BOOK.SIM");
    let quote_id = InstrumentId::from("QUOTE.SIM");
    let trade_id = InstrumentId::from("TRADE.SIM");
    let mark_id = InstrumentId::from("MARK.SIM");
    let index_id = InstrumentId::from("INDEX.SIM");
    let funding_id = InstrumentId::from("FUNDING.SIM");
    let close_id = InstrumentId::from("CLOSE.SIM");
    let status = instrument_status_with_ts(status_id, 10);
    let book = OrderBook::new(book_id, BookType::L2_MBP);
    let own_book = OwnOrderBook::new(own_book_id);
    let close = instrument_close_with_ts(close_id, 11);

    let quote = QuoteTick {
        instrument_id: quote_id,
        ..quote_tick_with_ts(13)
    };

    let trade = TradeTick {
        instrument_id: trade_id,
        ..trade_tick_with_ts(14)
    };

    let mark = mark_price_with_ts(mark_id, 15);
    let index = index_price_with_ts(index_id, 16);
    let funding = funding_rate_with_ts(funding_id, 17);

    let bar = Bar {
        bar_type: BarType::from("BAR.SIM-1-MINUTE-LAST-EXTERNAL"),
        ..bar_with_ts(12)
    };

    let bar_id = bar.bar_type.instrument_id();

    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    cache.add_instrument_status(status).unwrap();
    cache.add_order_book(book).unwrap();
    cache.add_own_order_book(own_book).unwrap();
    cache.add_instrument_close(close).unwrap();
    cache.add_bar(bar).unwrap();
    cache.add_quote(quote).unwrap();
    cache.add_trade(trade).unwrap();
    cache.add_mark_price(mark).unwrap();
    cache.add_index_price(index).unwrap();
    cache.add_funding_rate(funding).unwrap();

    let populated = cache.market_data_instrument_ids();
    cache.clear_own_order_books();
    let without_own_books = cache.market_data_instrument_ids();
    cache.reset();

    let mut expected = AHashSet::from([
        status_id,
        book_id,
        own_book_id,
        bar_id,
        quote_id,
        trade_id,
        mark_id,
        index_id,
        funding_id,
        close_id,
    ]);
    assert_eq!(populated, expected);
    expected.remove(&own_book_id);
    assert_eq!(without_own_books, expected);
    assert!(cache.market_data_instrument_ids().is_empty());
}

#[rstest]
#[should_panic(expected = "data_capacity")]
fn test_new_rejects_zero_data_capacity() {
    let config = CacheConfig {
        data_capacity: 0,
        ..Default::default()
    };

    let _cache = Cache::new(Some(config), None);
}

#[rstest]
#[should_panic(expected = "bar_capacity")]
fn test_new_rejects_zero_bar_capacity() {
    let config = CacheConfig {
        bar_capacity: 0,
        ..Default::default()
    };

    let _cache = Cache::new(Some(config), None);
}

#[rstest]
#[case(0, 1, "data_capacity")]
#[case(1, 0, "bar_capacity")]
fn test_try_new_returns_invalid_capacity(
    #[case] data_capacity: usize,
    #[case] bar_capacity: usize,
    #[case] expected_field: &str,
) {
    let config = CacheConfig {
        data_capacity,
        bar_capacity,
        ..Default::default()
    };

    let result = Cache::try_new(Some(config), None);

    assert!(
        matches!(result, Err(crate::config::ConfigError::Range { field, .. }) if field == expected_field)
    );
}

// -- ACCOUNT ---------------------------------------------------------------------------------

#[rstest]
fn test_cache_accounts_when_no_database(mut cache: Cache) {
    assert!(futures::executor::block_on(cache.cache_accounts()).is_ok());
}

/// An account's currencies must be persisted, or a restart cannot decode the account.
///
/// A `Currency` persists as its bare code, and an account can hold collateral in a currency no
/// instrument carries, so the currency record is the only way back.
#[rstest]
fn test_add_account_persists_account_currencies() {
    let (database, calls) = SnapshotBlobTestDatabase::database_recorder();
    let mut cache = Cache::new(None, Some(Box::new(database)));

    // A code the process has never registered, distinct per test: `CURRENCY_MAP` is global.
    let collateral = Currency::new("ZZACCT1", 4, 0, "Account Fixture One", CurrencyType::Crypto);
    let account = cash_account_with_balance(collateral);

    cache.add_account(account).unwrap();

    let persisted = calls.lock().currencies.clone();
    let found = persisted
        .iter()
        .find(|c| c.code.as_str() == "ZZACCT1")
        .expect("the account's balance currency must be persisted");
    assert_eq!(found.precision, 4);
    assert_eq!(found.name.as_str(), "Account Fixture One");
    assert_eq!(found.currency_type, CurrencyType::Crypto);
}

/// A margin requirement's currency is persisted too, since a `MarginBalance` holds `Money`.
#[rstest]
fn test_add_account_persists_margin_currencies() {
    let (database, calls) = SnapshotBlobTestDatabase::database_recorder();
    let mut cache = Cache::new(None, Some(Box::new(database)));

    let settlement = Currency::new(
        "ZZACCT4",
        4,
        0,
        "Account Fixture Four",
        CurrencyType::Crypto,
    );

    let balance = AccountBalance::new(
        Money::new(1_000.0, Currency::USD()),
        Money::new(0.0, Currency::USD()),
        Money::new(1_000.0, Currency::USD()),
    );

    let margin = MarginBalance::new(
        Money::new(10.0, settlement),
        Money::new(5.0, settlement),
        None,
    );

    let event = AccountState::new(
        AccountId::from("SIM-004"),
        AccountType::Margin,
        vec![balance],
        vec![margin],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    cache
        .add_account(AccountAny::from_events(std::slice::from_ref(&event)).unwrap())
        .unwrap();

    assert!(
        calls
            .lock()
            .currencies
            .iter()
            .any(|c| c.code.as_str() == "ZZACCT4"),
        "a margin's currency must be persisted"
    );
}

/// A database failure while saving currencies must not lose the in-memory update.
///
/// The event is applied before the currencies are persisted, as `update_account` orders it.
#[rstest]
fn test_update_account_state_applies_the_event_before_persisting_currencies(
    #[values(false, true)] fail_persistence_io: bool,
) {
    let mut cache = Cache::default();
    let account = cash_account_with_balance(Currency::USD());
    let account_id = account.id();
    let mut expected = account.clone();
    cache.add_account(account).unwrap();
    cache.set_database(Box::new(SnapshotBlobTestDatabase {
        fail_add_currency: true,
        fail_persistence_io,
        ..Default::default()
    }));

    let arrived = Currency::new(
        "ZZACCT5",
        4,
        0,
        "Account Fixture Five",
        CurrencyType::Crypto,
    );

    let event = account_state_with_balances(account_id, &[Currency::USD(), arrived]);
    expected.apply(event.clone()).unwrap();

    let result = cache.update_account_state(&event);

    result.unwrap();
    let account = cache
        .account_owned(&account_id)
        .expect("the account stays cached");
    assert!(
        account.balances().contains_key(&arrived),
        "the event is applied in memory before the currencies are persisted"
    );
    assert_eq!(
        serde_json::to_value(&account).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
}

/// The owned path keeps an account the caller took out, even when saving currencies fails.
#[rstest]
fn test_update_account_owned_keeps_the_account_when_persisting_currencies_fails(
    #[values(false, true)] fail_persistence_io: bool,
) {
    let mut cache = Cache::default();
    let account = cash_account_with_balance(Currency::USD());
    let account_id = account.id();
    cache.add_account(account).unwrap();
    cache.set_database(Box::new(SnapshotBlobTestDatabase {
        fail_add_currency: true,
        fail_persistence_io,
        ..Default::default()
    }));

    let arrived = Currency::new("ZZACCT6", 4, 0, "Account Fixture Six", CurrencyType::Crypto);
    let mut taken = cache
        .take_account(&account_id)
        .expect("the fill path takes the account");
    taken
        .apply(account_state_with_balances(
            account_id,
            &[Currency::USD(), arrived],
        ))
        .unwrap();
    let expected = taken.clone();

    let result = cache.update_account_owned(taken);

    result.unwrap();
    let account = cache
        .account_owned(&account_id)
        .expect("the account is back in the cache despite the failure");
    assert!(account.balances().contains_key(&arrived));
    assert_eq!(
        serde_json::to_value(&account).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
}

/// The same holds when an account is replaced rather than added.
#[rstest]
fn test_update_account_attempts_to_persist_account_currencies(
    #[values(false, true)] fail_persistence_io: bool,
) {
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    database.fail_persistence_io = fail_persistence_io;
    let mut cache = Cache::new(None, Some(Box::new(database)));

    let collateral = Currency::new("ZZACCT2", 4, 0, "Account Fixture Two", CurrencyType::Crypto);
    let account = cash_account_with_balance(collateral);

    cache.update_account(&account).unwrap();

    let persisted_currencies = if fail_persistence_io {
        vec![]
    } else {
        vec![collateral]
    };

    assert_eq!(calls.lock().currencies, persisted_currencies);
    assert_eq!(cache.currency(&collateral.code), Some(&collateral));
    assert_eq!(
        serde_json::to_value(&*cache.account(&account.id()).unwrap()).unwrap(),
        serde_json::to_value(&account).unwrap()
    );
    assert_eq!(
        calls.lock().metadata_writes,
        vec!["add_currency", "update_account"]
    );
}

/// And when a later state event introduces a currency the account did not hold before.
///
/// This is the load-bearing case: collateral can arrive after the account exists, so persisting
/// only on `add_account` would miss it.
#[rstest]
fn test_update_account_state_persists_a_new_balance_currency() {
    let (database, calls) = SnapshotBlobTestDatabase::database_recorder();
    let mut cache = Cache::new(None, Some(Box::new(database)));

    let initial = Currency::USD();
    let account = cash_account_with_balance(initial);
    let account_id = account.id();
    cache.add_account(account).unwrap();

    let arrived = Currency::new(
        "ZZACCT3",
        4,
        0,
        "Account Fixture Three",
        CurrencyType::Crypto,
    );

    let event = account_state_with_balances(account_id, &[initial, arrived]);
    cache.update_account_state(&event).unwrap();

    assert!(
        calls
            .lock()
            .currencies
            .iter()
            .any(|c| c.code.as_str() == "ZZACCT3"),
        "a currency introduced by an account state event must be persisted"
    );
}

fn account_state_with_balances(account_id: AccountId, currencies: &[Currency]) -> AccountState {
    let balances = currencies
        .iter()
        .map(|currency| {
            AccountBalance::new(
                Money::new(1_000.0, *currency),
                Money::new(0.0, *currency),
                Money::new(1_000.0, *currency),
            )
        })
        .collect();

    AccountState::new(
        account_id,
        AccountType::Cash,
        balances,
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    )
}

fn cash_account_with_balance(currency: Currency) -> AccountAny {
    let event = account_state_with_balances(AccountId::from("SIM-001"), &[currency]);
    AccountAny::from_events(std::slice::from_ref(&event)).unwrap()
}

#[rstest]
fn test_cache_add_account(mut cache: Cache) {
    let account = AccountAny::default();
    cache.add_account(account.clone()).unwrap();
    let result = cache.account(&account.id());
    assert!(result.is_some());
    assert_eq!(*result.unwrap(), account);
}

#[rstest]
fn test_cache_account_ref_when_some(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    cache.add_account(account.clone()).unwrap();

    let result = cache.account_ref(&account_id).unwrap();

    assert_eq!(*result, account);
}

#[rstest]
fn test_try_account_when_empty(cache: Cache) {
    let account_id = AccountId::test_default();

    let err = cache.try_account(&account_id).unwrap_err();

    assert_eq!(err, AccountLookupError::not_found(account_id));
    assert_eq!(
        err.to_string(),
        format!("{ACCOUNT_NOT_FOUND}: {account_id}")
    );
}

#[rstest]
fn test_try_account_when_some(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    cache.add_account(account.clone()).unwrap();

    let result = cache.try_account(&account_id).unwrap();

    assert_eq!(*result, account);
}

#[rstest]
fn test_try_account_ref_when_empty(cache: Cache) {
    let account_id = AccountId::test_default();

    let err = cache.try_account_ref(&account_id).unwrap_err();

    assert_eq!(err, AccountLookupError::not_found(account_id));
}

#[rstest]
fn test_try_account_ref_when_some(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    cache.add_account(account.clone()).unwrap();

    let result = cache.try_account_ref(&account_id).unwrap();

    assert_eq!(*result, account);
}

#[rstest]
fn test_cache_accounts_when_no_accounts_returns_empty(cache: Cache) {
    let result = cache.accounts(&AccountId::test_default());
    assert!(result.is_empty());
}

#[rstest]
fn test_cache_account_for_venue_returns_empty(cache: Cache) {
    let venue = Venue::test_default();
    let result = cache.account_for_venue(&venue);
    assert!(result.is_none());
}

#[rstest]
fn test_cache_account_for_venue_return_correct(mut cache: Cache) {
    let account = AccountAny::default();
    let venue = account.last_event().unwrap().account_id.get_issuer();
    cache.add_account(account.clone()).unwrap();
    let result = cache.account_for_venue(&venue);
    assert!(result.is_some());
    assert_eq!(*result.unwrap(), account);
}

#[rstest]
#[case::first_added_first(false)]
#[case::second_added_first(true)]
fn test_cache_account_for_venue_when_accounts_share_issuer_returns_none(
    mut cache: Cache,
    #[case] reversed: bool,
) {
    let venue = Venue::from("SIM");
    let account_a = AccountId::from("SIM-001");
    let account_b = AccountId::from("SIM-002");
    let state_a = make_cash_account_state(account_a, "100");
    let state_b = make_cash_account_state(account_b, "200");
    let mut states = vec![state_a, state_b];
    if reversed {
        states.reverse();
    }

    for state in states {
        let account = AccountAny::from_events(&[state]).unwrap();
        cache.add_account(account).unwrap();
    }

    let venue_lookup = |cache: &Cache| {
        (
            cache.account_id(&venue).copied(),
            cache.account_for_venue(&venue).map(|account| account.id()),
            cache
                .account_for_venue_owned(&venue)
                .map(|account| account.id()),
        )
    };

    let usd_total = |cache: &Cache, account_id: &AccountId| {
        cache.account(account_id).and_then(|account| {
            account
                .balance(Some(Currency::USD()))
                .map(|balance| balance.total)
        })
    };

    let added = venue_lookup(&cache);
    cache.clear_index();
    cache.build_index();
    let rebuilt = venue_lookup(&cache);

    assert_eq!(added, (None, None, None));
    assert_eq!(rebuilt, (None, None, None));
    assert_eq!(usd_total(&cache, &account_a), Some(Money::from("100 USD")));
    assert_eq!(usd_total(&cache, &account_b), Some(Money::from("200 USD")));
    assert!(cache.check_integrity());
}

#[rstest]
fn test_cache_take_account_returns_none_for_unknown(mut cache: Cache) {
    let result = cache.take_account(&AccountId::test_default());
    assert!(result.is_none());
}

#[rstest]
fn test_cache_update_account_owned_restores_venue_index(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    let venue = account_id.get_issuer();

    cache.add_account(account).unwrap();
    let account = cache.take_account(&account_id).unwrap();

    assert!(cache.account(&account_id).is_none());
    assert!(cache.account_for_venue(&venue).is_none());

    cache.update_account_owned(account.clone()).unwrap();

    assert_eq!(cache.account(&account_id).unwrap(), account);
    assert_eq!(cache.account_for_venue(&venue).unwrap(), account);
}

#[rstest]
fn test_cache_update_account_state_adds_new_account(mut cache: Cache) {
    let account = AccountAny::default();
    let event = account.last_event().unwrap();
    let account_id = event.account_id;
    let venue = account_id.get_issuer();

    cache.update_account_state(&event).unwrap();

    let cached = cache.account(&account_id).unwrap();
    assert_eq!(cached.id(), account_id);
    assert_eq!(cached.events(), vec![event]);
    assert_eq!(cached.balances(), account.balances());
    assert_eq!(cache.account_for_venue(&venue).unwrap().id(), account_id);
}

#[rstest]
fn test_cache_update_account_state_apply_failure_leaves_account_intact(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    let starting_balances = account.balances();

    let event = AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("-1 USD"),
            Money::from("0 USD"),
            Money::from("-1 USD"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::USD()),
    );

    cache.add_account(account).unwrap();
    let result = cache.update_account_state(&event);
    let cached = cache.account(&account_id).unwrap();

    let error = result.unwrap_err().to_string();
    assert!(error.contains("balance would be negative"));
    assert!(error.contains("borrowing not allowed"));
    assert_eq!(cached.balances(), starting_balances);
    assert_eq!(cached.events().len(), 1);
}

fn make_cash_account_state(account_id: AccountId, total_usd: &str) -> AccountState {
    AccountState::new(
        account_id,
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from(format!("{total_usd} USD")),
            Money::from("0 USD"),
            Money::from(format!("{total_usd} USD")),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::USD()),
    )
}

#[rstest]
#[case::alpha_first(false)]
#[case::bravo_first(true)]
fn test_cache_client_accounts_survive_index_rebuild_and_reset(
    mut cache: Cache,
    #[case] reversed: bool,
) {
    let alpha_id = ClientId::from("ALPHA");
    let bravo_id = ClientId::from("BRAVO");
    let alpha_account_id = AccountId::from("SIM-001");
    let bravo_account_id = AccountId::from("SIM-002");
    let replacement_account_id = AccountId::from("SIM-003");
    let mut registrations = vec![(alpha_id, alpha_account_id), (bravo_id, bravo_account_id)];
    if reversed {
        registrations.reverse();
    }

    for (client_id, account_id) in registrations {
        cache.add_client_account(client_id, account_id);
    }

    let resolve = |cache: &Cache| {
        (
            cache.account_id_for_client(&alpha_id).copied(),
            cache.account_id_for_client(&bravo_id).copied(),
        )
    };

    cache.clear_index();
    cache.build_index();
    let after_rebuild = resolve(&cache);
    cache.reset();
    let after_reset = resolve(&cache);
    cache.add_client_account(alpha_id, replacement_account_id);
    let after_replace = resolve(&cache);
    cache.remove_client_account(&alpha_id);
    let after_remove = resolve(&cache);

    assert_eq!(
        after_rebuild,
        (Some(alpha_account_id), Some(bravo_account_id))
    );
    assert_eq!(
        after_reset,
        (Some(alpha_account_id), Some(bravo_account_id))
    );
    assert_eq!(
        after_replace,
        (Some(replacement_account_id), Some(bravo_account_id))
    );
    assert_eq!(after_remove, (None, Some(bravo_account_id)));
}

#[rstest]
fn test_cache_client_routes_survive_index_rebuild_and_reset(mut cache: Cache) {
    let alpha_id = ClientId::from("ALPHA");
    let bravo_id = ClientId::from("BRAVO");
    let external_id = ClientId::from("EXTERNAL");
    let sim = Venue::from("SIM");
    let xnas = Venue::from("XNAS");
    cache.add_client_route(alpha_id, sim);
    cache.set_default_client(bravo_id);
    cache.add_external_exec_client(external_id);

    let resolve = |cache: &Cache| {
        (
            cache.client_id_for_venue(&sim).copied(),
            cache.client_id_for_venue(&xnas).copied(),
            cache.is_external_exec_client(&external_id),
            cache.is_external_exec_client(&alpha_id),
        )
    };

    cache.clear_index();
    cache.build_index();
    let after_rebuild = resolve(&cache);
    cache.reset();
    let after_reset = resolve(&cache);
    cache.remove_client_routes(&alpha_id);
    let after_remove_route = resolve(&cache);
    cache.remove_client_routes(&bravo_id);
    let after_remove_default = resolve(&cache);

    assert_eq!(after_rebuild, (Some(alpha_id), Some(bravo_id), true, false));
    assert_eq!(after_reset, (Some(alpha_id), Some(bravo_id), true, false));
    assert_eq!(
        after_remove_route,
        (Some(bravo_id), Some(bravo_id), true, false)
    );
    assert_eq!(after_remove_default, (None, None, true, false));
}

#[rstest]
fn test_cache_external_clients_are_independent_and_survive_reset(mut cache: Cache) {
    let data_ids = [
        ClientId::from("DATA-ALPHA"),
        ClientId::from("DATA-BRAVO"),
        ClientId::from("SHARED"),
    ];

    let exec_ids = [
        ClientId::from("EXEC-ALPHA"),
        ClientId::from("EXEC-BRAVO"),
        data_ids[2],
    ];

    for client_id in data_ids {
        cache.add_external_data_client(client_id);
    }

    for client_id in exec_ids {
        cache.add_external_exec_client(client_id);
    }

    let ids = [
        data_ids[0],
        data_ids[1],
        exec_ids[0],
        exec_ids[1],
        data_ids[2],
        ClientId::from("UNKNOWN"),
    ];

    let registrations = |cache: &Cache| {
        ids.map(|id| {
            (
                cache.is_external_data_client(&id),
                cache.is_external_exec_client(&id),
            )
        })
    };

    let registered = registrations(&cache);
    cache.clear_index();
    cache.build_index();
    let rebuilt = registrations(&cache);
    cache.reset();
    let reset = registrations(&cache);

    let expected = [
        (true, false),
        (true, false),
        (false, true),
        (false, true),
        (true, true),
        (false, false),
    ];

    assert_eq!([registered, rebuilt, reset], [expected; 3]);
    assert_eq!(
        cache
            .external_data_client_ids()
            .copied()
            .collect::<AHashSet<_>>(),
        AHashSet::from(data_ids)
    );
    assert_eq!(
        cache
            .external_exec_client_ids()
            .copied()
            .collect::<AHashSet<_>>(),
        AHashSet::from(exec_ids)
    );
}

#[rstest]
fn test_cache_execution_registrations_are_discoverable(mut cache: Cache) {
    let route = ClientId::from("ROUTE");
    let fallback = ClientId::from("FALLBACK");
    let account = AccountId::from("SIM-007");
    let venue = Venue::from("SIM");
    let strategy = StrategyId::from("STRATEGY-003");
    cache.add_client_account(route, account);
    cache.add_client_execution_settings(route, venue, OmsType::Hedging);
    cache.add_client_route(route, venue);
    cache.set_default_client(fallback);
    cache.set_strategy_oms_type(strategy, OmsType::Netting);

    assert_eq!(
        cache.client_accounts().collect::<Vec<_>>(),
        vec![(&route, &account)]
    );
    assert_eq!(
        cache.client_execution_settings().collect::<Vec<_>>(),
        vec![(route, venue, OmsType::Hedging)]
    );
    assert_eq!(
        cache.client_routes().collect::<Vec<_>>(),
        vec![(&venue, &route)]
    );
    assert_eq!(cache.default_client_id(), Some(fallback));
    assert_eq!(
        cache.strategy_oms_types().collect::<Vec<_>>(),
        vec![(&strategy, &OmsType::Netting)]
    );
}

#[rstest]
fn test_cache_account_mut_returns_none_for_missing_account(mut cache: Cache) {
    assert!(cache.account_mut(&AccountId::test_default()).is_none());
}

#[rstest]
fn test_cache_account_owned_returns_none_for_missing_account(cache: Cache) {
    assert!(cache.account_owned(&AccountId::test_default()).is_none());
}

#[rstest]
fn test_cache_account_for_venue_owned_returns_none_for_missing_venue(cache: Cache) {
    assert!(
        cache
            .account_for_venue_owned(&Venue::test_default())
            .is_none()
    );
}

#[rstest]
fn test_cache_account_mut_writes_propagate_to_subsequent_reads(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    let starting_event_count = account.events().len();
    cache.add_account(account).unwrap();

    let event = make_cash_account_state(account_id, "2000");

    cache
        .account_mut(&account_id)
        .unwrap()
        .apply(event.clone())
        .unwrap();

    let cached = cache.account(&account_id).unwrap();
    assert_eq!(cached.events().len(), starting_event_count + 1);
    assert_eq!(cached.events().last().unwrap(), &event);
}

#[rstest]
fn test_cache_account_owned_returns_independent_snapshot(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    let starting_event_count = account.events().len();
    cache.add_account(account).unwrap();

    let snapshot = cache.account_owned(&account_id).unwrap();

    let event = make_cash_account_state(account_id, "2000");
    cache
        .account_mut(&account_id)
        .unwrap()
        .apply(event)
        .unwrap();

    assert_eq!(snapshot.events().len(), starting_event_count);
    assert_eq!(
        cache.account(&account_id).unwrap().events().len(),
        starting_event_count + 1
    );
}

#[rstest]
fn test_cache_account_for_venue_owned_returns_independent_snapshot(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    let venue = account_id.get_issuer();
    let starting_event_count = account.events().len();
    cache.add_account(account).unwrap();

    let snapshot = cache.account_for_venue_owned(&venue).unwrap();

    let event = make_cash_account_state(account_id, "2000");
    cache
        .account_mut(&account_id)
        .unwrap()
        .apply(event)
        .unwrap();

    assert_eq!(snapshot.events().len(), starting_event_count);
    assert_eq!(
        cache.account_for_venue(&venue).unwrap().events().len(),
        starting_event_count + 1
    );
}

#[rstest]
fn test_update_account_reuses_existing_cell(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    cache.add_account(account.clone()).unwrap();

    let cell_ptr_before = cache.accounts.get(&account_id).unwrap().as_ptr();

    cache.update_account(&account).unwrap();

    let cell_ptr_after = cache.accounts.get(&account_id).unwrap().as_ptr();

    assert_eq!(
        cell_ptr_before, cell_ptr_after,
        "update_account must reuse the existing cell"
    );
}

#[rstest]
fn test_update_account_state_grows_event_log_in_place(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    let starting_event_count = account.events().len();
    cache.add_account(account).unwrap();

    let cell_ptr_before = cache.accounts.get(&account_id).unwrap().as_ptr();

    let event = make_cash_account_state(account_id, "2000");
    cache.update_account_state(&event).unwrap();

    let cell_ptr_after = cache.accounts.get(&account_id).unwrap().as_ptr();

    let cached = cache.account(&account_id).unwrap();
    assert_eq!(cached.events().len(), starting_event_count + 1);
    assert_eq!(cached.events().last().unwrap(), &event);
    assert_eq!(
        cell_ptr_before, cell_ptr_after,
        "update_account_state must apply in place, not replace the cell"
    );
}

#[rstest]
fn test_update_account_state_creates_wallet_account(mut cache: Cache) {
    let account_id = AccountId::from("WALLET-001");

    let event = AccountState::new(
        account_id,
        AccountType::Wallet,
        vec![
            AccountBalance::new(
                Money::from("10 ETH"),
                Money::from("0 ETH"),
                Money::from("10 ETH"),
            ),
            AccountBalance::new(
                Money::from("25000 USDC"),
                Money::from("0 USDC"),
                Money::from("25000 USDC"),
            ),
        ],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    );

    cache.update_account_state(&event).unwrap();

    let cached = cache.account(&account_id).unwrap();
    assert!(matches!(&*cached, AccountAny::Wallet(_)));
    assert_eq!(cached.events(), vec![event]);

    let balances = cached.balances();
    assert_eq!(
        balances.get(&Currency::ETH()).map(|b| b.total),
        Some(Money::from("10 ETH"))
    );
    assert_eq!(
        balances.get(&Currency::USDC()).map(|b| b.total),
        Some(Money::from("25000 USDC"))
    );
}

#[rstest]
fn test_take_account_preserves_cell_when_aliased(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    cache.add_account(account.clone()).unwrap();

    // Manufacture an aliased SharedCell handle by cloning the inner Rc.
    // This violates the sole-owner invariant; take_account must preserve the cache entry.
    let _alias = cache.accounts.get(&account_id).unwrap().clone();
    let result = cache.take_account(&account_id);

    assert_eq!(result, None);
    assert_eq!(*cache.account(&account_id).unwrap(), account);
}

#[rstest]
fn test_take_account_preserves_cell_when_aliased_and_borrowed(mut cache: Cache) {
    let account = AccountAny::default();
    let account_id = account.id();
    cache.add_account(account.clone()).unwrap();
    let alias = cache.accounts.get(&account_id).unwrap().clone();
    let borrow = alias.borrow_mut();

    let result = cache.take_account(&account_id);

    assert_eq!(cache.account_owned(&account_id), None);
    drop(borrow);
    assert_eq!(result, None);
    assert_eq!(*cache.account(&account_id).unwrap(), account);
}

#[rstest]
#[case::matching(true)]
#[case::non_matching(false)]
fn test_cache_accounts_filters_by_id(mut cache: Cache, #[case] matching: bool) {
    let account = AccountAny::default();
    let account_id = account.id();
    cache.add_account(account.clone()).unwrap();
    if matching {
        let result = cache.accounts(&account_id);
        assert_eq!(result.len(), 1);
        assert_eq!(*result[0], account);
    } else {
        let result = cache.accounts(&AccountId::from("OTHER-001"));
        assert!(result.is_empty());
    }
}

#[rstest]
fn test_accounts_all_owned_returns_every_account(mut cache: Cache) {
    let account = AccountAny::default();
    cache.add_account(account).unwrap();
    let all = cache.accounts_all_owned();
    assert_eq!(all.len(), 1);
}

#[rstest]
fn test_get_mark_xrate_returns_none(cache: Cache) {
    // When no mark xrate is set for (USD, EUR), it should return None
    assert!(
        cache
            .get_mark_xrate(Currency::USD(), Currency::EUR())
            .is_none()
    );
}

#[rstest]
fn test_set_and_get_mark_xrate(mut cache: Cache) {
    // Set a mark xrate for (USD, EUR) and check both forward and inverse rates
    let xrate = 1.25;
    cache.set_mark_xrate(Currency::USD(), Currency::EUR(), xrate);
    assert_eq!(
        cache.get_mark_xrate(Currency::USD(), Currency::EUR()),
        Some(xrate)
    );
    assert_eq!(
        cache.get_mark_xrate(Currency::EUR(), Currency::USD()),
        Some(1.0 / xrate)
    );
}

#[rstest]
fn test_clear_mark_xrate(mut cache: Cache) {
    // Set a rate and then clear the forward key
    let xrate = 1.25;
    cache.set_mark_xrate(Currency::USD(), Currency::EUR(), xrate);
    assert!(
        cache
            .get_mark_xrate(Currency::USD(), Currency::EUR())
            .is_some()
    );
    cache.clear_mark_xrate(Currency::USD(), Currency::EUR());
    assert_eq!(
        cache.mark_xrates().collect::<Vec<_>>(),
        vec![(Currency::EUR(), Currency::USD(), 0.8)]
    );
    assert!(
        cache
            .get_mark_xrate(Currency::USD(), Currency::EUR())
            .is_none()
    );
    assert_eq!(
        cache.get_mark_xrate(Currency::EUR(), Currency::USD()),
        Some(1.0 / xrate)
    );
}

#[rstest]
fn test_clear_mark_xrates(mut cache: Cache) {
    // Set two mark xrates and then clear them all
    cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 1.25);
    cache.set_mark_xrate(Currency::AUD(), Currency::USD(), 0.75);
    cache.clear_mark_xrates();
    assert!(
        cache
            .get_mark_xrate(Currency::USD(), Currency::EUR())
            .is_none()
    );
    assert!(
        cache
            .get_mark_xrate(Currency::EUR(), Currency::USD())
            .is_none()
    );
    assert!(
        cache
            .get_mark_xrate(Currency::AUD(), Currency::USD())
            .is_none()
    );
    assert!(
        cache
            .get_mark_xrate(Currency::USD(), Currency::AUD())
            .is_none()
    );
}

#[rstest]
#[should_panic(expected = "xrate was zero")]
fn test_set_mark_xrate_panics_on_zero(mut cache: Cache) {
    // Setting a mark xrate of zero should panic
    cache.set_mark_xrate(Currency::USD(), Currency::EUR(), 0.0);
}

#[rstest]
fn test_algorithm_handoff_is_cleared_on_order_transition_purge_and_reset() {
    let mut cache = Cache::default();
    let instrument_id = audusd_sim().id();
    let ids = ["O-HANDOFF-1", "O-HANDOFF-2"].map(ClientOrderId::from);

    let [primary, other] = ids.map(|client_order_id| {
        OrderTestBuilder::new(OrderType::Market)
            .client_order_id(client_order_id)
            .instrument_id(instrument_id)
            .quantity(Quantity::from(1))
            .build()
    });

    for order in [&primary, &other] {
        cache.add_order(order.clone(), None, None, false).unwrap();
        cache.mark_order_algorithm_handoff(order.client_order_id());
    }

    assert!(ids.iter().all(|id| cache.is_order_algorithm_handed_off(id)));
    cache
        .update_order(&TestOrderEventStubs::submitted(
            &primary,
            AccountId::test_default(),
        ))
        .unwrap();
    assert!(!cache.is_order_algorithm_handed_off(&ids[0]));
    assert!(cache.is_order_algorithm_handed_off(&ids[1]));

    cache.purge_order(ids[1], false).unwrap();
    assert!(!cache.is_order_algorithm_handed_off(&ids[1]));
    cache.add_order(other, None, None, false).unwrap();
    cache.mark_order_algorithm_handoff(ids[1]);
    cache.reset();

    assert!(
        ids.iter()
            .all(|id| !cache.is_order_algorithm_handed_off(id))
    );
}

#[rstest]
fn test_purge_order() {
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);

    // Create an order and fill to generate a position
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    let client_order_id = order.client_order_id();

    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        Some(TradeId::new("T-1")),
        Some(PositionId::new("P-123456")),
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );

    cache.add_order(order, None, None, false).unwrap();

    let mut position = Position::new(&audusd_sim, filled.into());
    let position_id = position.id;
    cache.add_position(&position, OmsType::Netting).unwrap();

    // Close the position to test purging from closed positions
    let order_close = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-2"))
        .build();

    let filled_close = TestOrderEventStubs::filled(
        &order_close,
        &audusd_sim,
        Some(TradeId::new("T-2")),
        Some(position_id),
        Some(Price::from("1.00010")),
        None,
        None,
        None,
        None,
        None,
    );

    position.apply(&filled_close.into());
    cache.update_position(&position).unwrap();

    // Verify position is now closed
    assert!(position.is_closed());

    // Verify the order exists
    assert!(cache.order_exists(&client_order_id));
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);

    // Add the closing order to cache so it can be purged
    let client_order_id_close = order_close.client_order_id();
    cache
        .add_order(order_close, Some(position_id), None, false)
        .unwrap();

    // Purge both orders - fills should NOT be purged from the position
    cache.purge_order(client_order_id, false).unwrap();
    cache.purge_order(client_order_id_close, false).unwrap();

    // Verify the orders are gone
    assert!(!cache.order_exists(&client_order_id));
    assert!(!cache.order_exists(&client_order_id_close));
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 0);
    // Verify position fills are preserved (purge_order doesn't touch position fills)
    assert_eq!(cache.position(&position_id).unwrap().event_count(), 2);
}

#[rstest]
#[case::single(false)]
#[case::bulk(true)]
fn test_purge_reversal_order_preserves_position_history(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] bulk: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let (source_id, destination_id, entry_id, reversal_id) =
        cache_hedging_reversal(&mut cache, &instrument, 0, true);
    assert_eq!(
        cache.order_ref(&reversal_id).unwrap().position_id(),
        Some(destination_id),
    );
    let positions_before = [source_id, destination_id]
        .map(|id| serde_json::to_value(&*cache.position_ref(&id).unwrap()).unwrap());
    if bulk {
        cache
            .purge_closed_orders(UnixNanos::from(1), 0, false)
            .unwrap();
    } else {
        cache.purge_order(reversal_id, false).unwrap();
    }

    assert!(!cache.order_exists(&reversal_id));
    assert_eq!(cache.position_id(&reversal_id), None);

    let mut expected_source_orders = if bulk {
        AHashSet::new()
    } else {
        AHashSet::from([entry_id])
    };

    assert_eq!(
        order_id_set(&cache.orders_for_position(&source_id)),
        expected_source_orders
    );
    assert!(cache.orders_for_position(&destination_id).is_empty());
    assert_eq!(
        [source_id, destination_id]
            .map(|id| serde_json::to_value(&*cache.position_ref(&id).unwrap()).unwrap()),
        positions_before,
    );
    assert!(cache.check_integrity());

    let account_id = cache.position_ref(&source_id).unwrap().account_id;
    let restored = cache
        .order_for_runtime_report(
            Some(reversal_id),
            VenueOrderId::new("V-PURGE-REVERSAL"),
            account_id,
            instrument.id(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(restored.position_id(), Some(destination_id));
    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));
    expected_source_orders.insert(reversal_id);
    assert_eq!(
        order_id_set(&cache.orders_for_position(&source_id)),
        expected_source_orders,
    );
    assert_eq!(
        order_id_set(&cache.orders_for_position(&destination_id)),
        AHashSet::from([reversal_id]),
    );
    assert!(cache.check_integrity());
}

#[rstest]
#[case::split_only(false)]
#[case::with_remainder(true)]
fn test_purge_reversal_source_preserves_surviving_links(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] fill_remainder: bool,
    #[values(false, true)] bulk: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let (source_id, destination_id, entry_id, reversal_id) =
        cache_hedging_reversal(&mut cache, &instrument, 0, fill_remainder);
    let source_order_id = ClientOrderId::new("O-PENDING-SOURCE");
    let destination_order_id = ClientOrderId::new("O-PENDING-DESTINATION");

    for (order_id, position_id) in [
        (source_order_id, source_id),
        (destination_order_id, destination_id),
    ] {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(order_id)
            .quantity(Quantity::from(25_000))
            .price(Price::from("1.00000"))
            .build();
        cache
            .add_order(order, Some(position_id), None, false)
            .unwrap();
    }

    assert_eq!(
        order_id_set(&cache.orders_for_position(&source_id)),
        AHashSet::from([entry_id, reversal_id, source_order_id]),
    );

    if bulk {
        cache
            .purge_closed_positions(UnixNanos::from(1), 0, false)
            .unwrap();
    } else {
        cache.purge_position(source_id, false).unwrap();
    }

    let assert_links = |cache: &mut Cache| {
        assert!(!cache.position_exists(&source_id));
        assert_eq!(cache.position_id(&entry_id), None);
        assert_eq!(cache.position_id(&source_order_id), None);
        assert!(cache.orders_for_position(&source_id).is_empty());
        assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));
        assert_eq!(
            cache.position_id(&destination_order_id),
            Some(&destination_id)
        );
        assert_eq!(
            order_id_set(&cache.orders_for_position(&destination_id)),
            AHashSet::from([reversal_id, destination_order_id]),
        );
        assert_eq!(
            cache
                .hedging_flip_position_ids(reversal_id)
                .unwrap_err()
                .to_string(),
            format!("missing virtual flip source fragment for order {reversal_id}"),
        );
        assert!(cache.check_integrity());
    };

    assert_links(&mut cache);
    cache.build_index();
    assert_links(&mut cache);
}

#[rstest]
#[case::different_snapshot(false)]
#[case::reopened_destination(true)]
fn test_purge_reversal_source_preserves_destination_on_rebuild(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] reopen_destination: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let (source_id, destination_id, _, reversal_id) =
        cache_hedging_reversal(&mut cache, &instrument, 0, true);
    if reopen_destination {
        let mut closing = cache.position_ref(&source_id).unwrap().events[0].clone();
        closing.client_order_id = ClientOrderId::new("O-CLOSE-DESTINATION");
        closing.trade_id = TradeId::new("T-CLOSE-DESTINATION");
        closing.event_id = UUID4::new();
        closing.position_id = Some(destination_id);
        closing.ts_event = UnixNanos::from(1);
        cache
            .update_position_from_fill(destination_id, &closing)
            .unwrap();
        assert!(cache.is_position_closed(&destination_id));

        let mut opening = closing;
        opening.client_order_id = ClientOrderId::new("O-REOPEN-DESTINATION");
        opening.trade_id = TradeId::new("T-REOPEN-DESTINATION");
        opening.event_id = UUID4::new();
        opening.order_side = OrderSide::Sell;
        opening.last_qty = Quantity::from(25_000);
        opening.ts_event = UnixNanos::from(2);
        let reopened = Position::new(&instrument, opening);
        cache
            .replace_position(&reopened, OmsType::Hedging, false, true)
            .unwrap();
        let destination = cache.position_ref(&destination_id).unwrap();
        assert_eq!(destination.client_order_ids(), [reopened.opening_order_id]);
        assert_eq!(
            destination
                .fill_fragments(reversal_id, TradeId::new("T-PURGE-REVERSAL"))
                .len(),
            1
        );
    } else {
        let other_position = snapshot_test_position();
        let mut order = cache.order_owned(&reversal_id).unwrap();
        cache
            .add_position_without_order(&other_position, OmsType::Hedging)
            .unwrap();
        order.set_position_id(Some(other_position.id));
        cache.replace_order(&order).unwrap();
        assert_eq!(
            cache.order_ref(&reversal_id).unwrap().position_id(),
            Some(other_position.id),
        );
    }

    cache.purge_position(source_id, false).unwrap();
    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));

    cache.build_index();

    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));
    assert_eq!(
        order_id_set(&cache.orders_for_position(&destination_id)),
        AHashSet::from([reversal_id]),
    );
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_reversal_source_preserves_applied_opening_void(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[values(false, true)] purge_before_void: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let (source_id, destination_id, _, reversal_id) =
        cache_hedging_reversal(&mut cache, &instrument, 0, false);
    let reversal = cache.order_owned(&reversal_id).unwrap();

    let OrderEventAny::Filled(fill) = reversal.last_event() else {
        unreachable!();
    };

    let voided_qty = Quantity::from(25_000);
    let mut correction = reversal_fill_void(fill, voided_qty);
    correction.is_reopened = true;

    if purge_before_void {
        cache.purge_position(source_id, false).unwrap();
    }

    let mut destination = cache.position_owned(&destination_id).unwrap();
    destination
        .apply_fill_void(correction.clone(), voided_qty, None)
        .unwrap();
    cache.update_position(&destination).unwrap();
    let corrected = cache
        .update_order(&OrderEventAny::FillVoided(correction))
        .unwrap();
    assert_eq!(destination.quantity, Quantity::from(25_000));
    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));

    if !purge_before_void {
        assert_eq!(
            cache.hedging_flip_position_ids(reversal_id).unwrap(),
            Some([source_id, destination_id]),
        );
        cache.purge_position(source_id, false).unwrap();
    }

    cache.build_index();
    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));

    let mut database = SnapshotBlobTestDatabase::with_position_oms(destination, OmsType::Hedging);
    database.orders.insert(reversal_id, corrected);
    database.order_positions.insert(reversal_id, destination_id);
    cache.set_database(Box::new(database));
    futures::executor::block_on(cache.reload()).unwrap();
    cache.build_index();

    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));
    assert_eq!(
        order_id_set(&cache.orders_for_position(&destination_id)),
        AHashSet::from([reversal_id]),
    );
    assert_eq!(
        cache
            .hedging_flip_position_ids(reversal_id)
            .unwrap_err()
            .to_string(),
        format!("missing virtual flip source fragment for order {reversal_id}"),
    );
}

#[rstest]
fn test_purge_reversal_source_preserves_applied_pre_flip_void(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let (source_id, destination_id, _, reversal_id) =
        cache_hedging_reversal(&mut cache, &instrument, 25_000, false);
    let mut source = cache.position_owned(&source_id).unwrap();
    let fill = source.events[1].clone();
    assert_eq!(fill.trade_id, TradeId::new("T-PURGE-PRE-FLIP"));
    let voided_qty = Quantity::from(10_000);
    let mut correction = reversal_fill_void(&fill, voided_qty);
    correction.is_reopened = true;
    source
        .apply_fill_void(correction.clone(), voided_qty, None)
        .unwrap();
    cache.update_position(&source).unwrap();
    let corrected = cache
        .update_order(&OrderEventAny::FillVoided(correction))
        .unwrap();
    assert_eq!(source.quantity, voided_qty);

    let mut closing = fill;
    closing.client_order_id = ClientOrderId::new("O-RECLOSE-SOURCE");
    closing.trade_id = TradeId::new("T-RECLOSE-SOURCE");
    closing.event_id = UUID4::new();
    closing.last_qty = voided_qty;
    closing.ts_event = UnixNanos::from(1);
    cache
        .update_position_from_fill(source_id, &closing)
        .unwrap();
    assert!(cache.is_position_closed(&source_id));
    cache.purge_position(source_id, false).unwrap();
    assert!(!cache.position_exists(&source_id));
    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));

    cache.build_index();
    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));

    let destination = cache.position_owned(&destination_id).unwrap();
    assert_eq!(destination.quantity, Quantity::from(50_000));
    assert!(destination.fill_voids.is_empty());
    let mut database = SnapshotBlobTestDatabase::with_position_oms(destination, OmsType::Hedging);
    database.orders.insert(reversal_id, corrected);
    database.order_positions.insert(reversal_id, destination_id);
    cache.set_database(Box::new(database));
    futures::executor::block_on(cache.reload()).unwrap();
    cache.build_index();

    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));
    assert_eq!(
        order_id_set(&cache.orders_for_position(&destination_id)),
        AHashSet::from([reversal_id]),
    );
    assert_eq!(
        cache
            .hedging_flip_position_ids(reversal_id)
            .unwrap_err()
            .to_string(),
        format!("missing virtual flip source fragment for order {reversal_id}"),
    );
}

#[rstest]
#[case::complete(25_000, true, false)]
#[case::stale(10_000, false, false)]
#[case::complete_with_destination_void(25_000, true, true)]
#[case::stale_with_destination_void(10_000, false, true)]
fn test_purge_reversal_destination_preserves_reopened_source(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] persisted_voided_qty: u64,
    #[case] keep_link_on_reload: bool,
    #[case] void_remainder: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let (source_id, destination_id, _, reversal_id) =
        cache_hedging_reversal(&mut cache, &instrument, 0, void_remainder);
    let reversal = cache.order_owned(&reversal_id).unwrap();
    let mut destination = cache.position_owned(&destination_id).unwrap();

    if void_remainder {
        let OrderEventAny::Filled(remainder) = reversal.last_event() else {
            unreachable!();
        };

        let quantity = Quantity::from(50_000);
        let mut remainder_void = reversal_fill_void(remainder, quantity);
        remainder_void.is_reopened = true;
        destination
            .apply_fill_void(remainder_void.clone(), quantity, None)
            .unwrap();
        cache.update_position(&destination).unwrap();
        cache
            .update_order(&OrderEventAny::FillVoided(remainder_void))
            .unwrap();
    }

    let mut source = cache.position_owned(&source_id).unwrap();
    let mut persisted_source = source.clone();
    let correction = cache_void_reversal_split(&mut cache, &mut source, &mut destination);
    persisted_source
        .apply_fill_void(correction, Quantity::from(persisted_voided_qty), None)
        .unwrap();
    let corrected = cache.order_owned(&reversal_id).unwrap();

    assert_eq!(source.quantity, Quantity::from(25_000));
    assert!(destination.is_closed());
    assert_eq!(
        cache.hedging_flip_position_ids(reversal_id).unwrap(),
        Some([destination_id, source_id]),
    );
    cache.purge_position(destination_id, false).unwrap();
    assert!(!cache.position_exists(&destination_id));
    assert_eq!(cache.position_id(&reversal_id), Some(&source_id));

    cache.build_index();
    assert_eq!(cache.position_id(&reversal_id), Some(&source_id));

    let mut database =
        SnapshotBlobTestDatabase::with_position_oms(persisted_source, OmsType::Hedging);
    database.orders.insert(reversal_id, corrected);
    database.order_positions.insert(reversal_id, source_id);
    cache.set_database(Box::new(database));
    futures::executor::block_on(cache.reload()).unwrap();
    cache.build_index();

    assert_eq!(
        cache.position_id(&reversal_id),
        keep_link_on_reload.then_some(&source_id),
    );
    assert_eq!(
        order_id_set(&cache.orders_for_position(&source_id)),
        AHashSet::from([reversal_id]),
    );
    assert_eq!(
        cache
            .hedging_flip_position_ids(reversal_id)
            .unwrap_err()
            .to_string(),
        format!("missing virtual flip fragment for order {reversal_id}"),
    );
}

#[rstest]
#[case::uncorrected(0, false, false)]
#[case::opening_void(10_000, false, false)]
#[case::stale_opening_void(10_000, true, false)]
#[case::split_void(35_000, false, false)]
#[case::stale_split_void(35_000, true, false)]
#[case::both_destinations_purged(35_000, false, true)]
fn test_purge_first_reversal_destination_preserves_second_flip(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] second_void: u64,
    #[case] stale_destination: bool,
    #[case] purge_both: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let (source_id, first_destination_id, _, reversal_id) =
        cache_hedging_reversal(&mut cache, &instrument, 0, false);
    let mut source = cache.position_owned(&source_id).unwrap();
    let mut first_destination = cache.position_owned(&first_destination_id).unwrap();
    cache_void_reversal_split(&mut cache, &mut source, &mut first_destination);
    let reversal = cache.order_owned(&reversal_id).unwrap();

    let second_destination_id = PositionId::new("P-PURGE-SECOND-DESTINATION");

    let OrderEventAny::Filled(second_fill) = OrderFilledTestBuilder::new(&reversal, &instrument)
        .trade_id(TradeId::new("T-PURGE-SECOND-FLIP"))
        .position_id(source_id)
        .last_qty(Quantity::from(50_000))
        .build()
    else {
        unreachable!();
    };

    cache
        .update_order(&OrderEventAny::Filled(second_fill.clone()))
        .unwrap();
    let (closing, opening) = second_fill
        .split_for_position_flip(source.quantity, Some(second_destination_id), UUID4::new())
        .unwrap();
    cache
        .update_position_from_fill(source_id, &closing)
        .unwrap();
    let mut second_destination = Position::new(&instrument, opening);
    cache
        .add_position(&second_destination, OmsType::Hedging)
        .unwrap();

    let original_destination = second_destination.clone();

    if second_void != 0 {
        let mut correction = reversal_fill_void(&second_fill, Quantity::from(second_void));
        correction.is_reopened = true;
        let opening_void = second_void.min(25_000);
        second_destination
            .apply_fill_void(correction.clone(), Quantity::from(opening_void), None)
            .unwrap();
        cache.update_position(&second_destination).unwrap();
        if second_void > opening_void {
            let mut source = cache.position_owned(&source_id).unwrap();
            source
                .apply_fill_void(
                    correction.clone(),
                    Quantity::from(second_void - opening_void),
                    None,
                )
                .unwrap();
            cache.update_position(&source).unwrap();
            assert_eq!(source.quantity, Quantity::from(10_000));
        }

        cache
            .update_order(&OrderEventAny::FillVoided(correction))
            .unwrap();
        assert_eq!(
            second_destination.quantity,
            Quantity::from(25_000 - opening_void)
        );
    }

    let route = if second_void > 25_000 {
        [second_destination_id, source_id]
    } else {
        [source_id, second_destination_id]
    };

    let current_id = route[1];
    assert_eq!(
        cache.hedging_flip_position_ids(reversal_id).unwrap(),
        Some(route),
    );

    if purge_both {
        cache
            .purge_closed_positions(UnixNanos::from(u64::MAX), 0, false)
            .unwrap();
        assert!(!cache.position_exists(&second_destination_id));
    } else {
        cache.purge_position(first_destination_id, false).unwrap();
    }

    assert!(!cache.position_exists(&first_destination_id));
    assert_eq!(cache.position_id(&reversal_id), Some(&current_id));

    cache.build_index();
    assert_eq!(cache.position_id(&reversal_id), Some(&current_id));

    let persisted_destination = if stale_destination {
        original_destination
    } else {
        second_destination
    };

    let mut database = SnapshotBlobTestDatabase::with_position_oms(
        cache.position_owned(&source_id).unwrap(),
        OmsType::Hedging,
    );

    if !purge_both {
        let destination_db =
            SnapshotBlobTestDatabase::with_position_oms(persisted_destination, OmsType::Hedging);
        database.positions.extend(destination_db.positions);
        database.general.extend(destination_db.general);
    }

    database
        .orders
        .insert(reversal_id, cache.order_owned(&reversal_id).unwrap());
    database.order_positions.insert(reversal_id, current_id);
    cache.set_database(Box::new(database));
    futures::executor::block_on(cache.reload()).unwrap();
    cache.build_index();

    assert_eq!(
        cache.position_id(&reversal_id),
        (!stale_destination).then_some(&current_id)
    );
    assert_eq!(
        cache
            .hedging_flip_position_ids(reversal_id)
            .unwrap_err()
            .to_string(),
        format!("missing virtual flip fragment for order {reversal_id}"),
    );
}

#[rstest]
#[case::complete(false)]
#[case::stale(true)]
fn test_purge_reclosed_reversal_source_preserves_corrected_destination(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] stale_destination: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let (source_id, destination_id, _, reversal_id) =
        cache_hedging_reversal(&mut cache, &instrument, 0, false);
    let mut source = cache.position_owned(&source_id).unwrap();
    let mut destination = cache.position_owned(&destination_id).unwrap();
    let original_destination = destination.clone();
    cache_void_reversal_split(&mut cache, &mut source, &mut destination);

    let mut closing = source.events.last().unwrap().clone();
    closing.client_order_id = ClientOrderId::new("O-RECLOSE-CORRECTED-SOURCE");
    closing.trade_id = TradeId::new("T-RECLOSE-CORRECTED-SOURCE");
    closing.event_id = UUID4::new();
    closing.last_qty = Quantity::from(25_000);
    closing.ts_event = UnixNanos::from(1);
    cache
        .update_position_from_fill(source_id, &closing)
        .unwrap();
    assert!(cache.is_position_closed(&source_id));
    assert!(cache.is_position_closed(&destination_id));
    cache.build_index();
    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));

    cache.purge_position(source_id, false).unwrap();
    assert!(!cache.position_exists(&source_id));
    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));
    cache.build_index();
    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));

    let persisted_destination = if stale_destination {
        original_destination
    } else {
        destination
    };

    let mut database =
        SnapshotBlobTestDatabase::with_position_oms(persisted_destination, OmsType::Hedging);
    database
        .orders
        .insert(reversal_id, cache.order_owned(&reversal_id).unwrap());
    database.order_positions.insert(reversal_id, destination_id);
    cache.set_database(Box::new(database));
    futures::executor::block_on(cache.reload()).unwrap();
    cache.build_index();

    assert_eq!(
        cache.position_id(&reversal_id),
        (!stale_destination).then_some(&destination_id),
    );
    assert_eq!(
        cache
            .hedging_flip_position_ids(reversal_id)
            .unwrap_err()
            .to_string(),
        format!("missing virtual flip source fragment for order {reversal_id}"),
    );
}

fn cache_void_reversal_split(
    cache: &mut Cache,
    source: &mut Position,
    destination: &mut Position,
) -> OrderFillVoided {
    let opening = &destination.events[0];
    let closing = source.events.last().unwrap();
    assert_eq!(opening.causation_id, Some(closing.event_id));
    let mut correction = reversal_fill_void(closing, Quantity::from(75_000));
    correction.is_reopened = true;
    source
        .apply_fill_void(correction.clone(), Quantity::from(25_000), None)
        .unwrap();
    destination
        .apply_fill_void(correction.clone(), Quantity::from(50_000), None)
        .unwrap();
    cache.update_position(source).unwrap();
    cache.update_position(destination).unwrap();
    cache
        .update_order(&OrderEventAny::FillVoided(correction.clone()))
        .unwrap();
    correction
}

#[rstest]
#[case::in_memory(None, true)]
#[case::reload_no_void(Some(0), true)]
#[case::reload_stale_void(Some(10_000), true)]
#[case::reload_missing_trade(Some(0), false)]
fn test_purge_reversal_source_keeps_fill_void_reindex_strict(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] persisted_voided_qty: Option<u64>,
    #[case] position_has_remainder: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let (source_id, destination_id, _, reversal_id) =
        cache_hedging_reversal(&mut cache, &instrument, 0, position_has_remainder);
    if !position_has_remainder {
        let reversal = cache.order_ref(&reversal_id).unwrap();
        let remainder = OrderFilledTestBuilder::new(&reversal, &instrument)
            .trade_id(TradeId::new("T-PURGE-REMAINDER"))
            .position_id(destination_id)
            .last_qty(Quantity::from(50_000))
            .build();
        drop(reversal);
        cache.update_order(&remainder).unwrap();
    }

    let reversal = cache.order_owned(&reversal_id).unwrap();

    let OrderEventAny::Filled(fill) = reversal.last_event() else {
        unreachable!();
    };

    let correction = OrderEventAny::FillVoided(reversal_fill_void(fill, Quantity::from(25_000)));
    cache.purge_position(source_id, false).unwrap();
    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));

    let corrected = cache.update_order(&correction).unwrap();

    assert_eq!(corrected.filled_qty(), Quantity::from(175_000));
    assert_eq!(cache.position_id(&reversal_id), None);

    if let Some(persisted_voided_qty) = persisted_voided_qty {
        let mut destination = cache.position_owned(&destination_id).unwrap();

        if persisted_voided_qty != 0 {
            let quantity = Quantity::from(persisted_voided_qty);
            let prior = reversal_fill_void(fill, quantity);
            destination.apply_fill_void(prior, quantity, None).unwrap();
        }

        let mut database =
            SnapshotBlobTestDatabase::with_position_oms(destination, OmsType::Hedging);
        database.orders.insert(reversal_id, corrected);
        database.order_positions.insert(reversal_id, destination_id);
        cache.set_database(Box::new(database));
        futures::executor::block_on(cache.reload()).unwrap();
        assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));
    }

    cache.build_index();

    assert_eq!(cache.position_id(&reversal_id), None);
}

fn reversal_fill_void(fill: &OrderFilled, voided_qty: Quantity) -> OrderFillVoided {
    OrderFillVoidedSpec::builder()
        .trader_id(fill.trader_id)
        .strategy_id(fill.strategy_id)
        .instrument_id(fill.instrument_id)
        .client_order_id(fill.client_order_id)
        .venue_order_id(fill.venue_order_id)
        .account_id(fill.account_id)
        .trade_id(fill.trade_id)
        .voided_qty(voided_qty)
        .order_side(fill.order_side)
        .order_type(fill.order_type)
        .last_px(fill.last_px)
        .currency(fill.currency)
        .liquidity_side(fill.liquidity_side)
        .position_id(fill.position_id.unwrap())
        .build()
}

fn cache_hedging_reversal(
    cache: &mut Cache,
    instrument: &InstrumentAny,
    pre_flip_qty: u64,
    fill_remainder: bool,
) -> (PositionId, PositionId, ClientOrderId, ClientOrderId) {
    let source_id = PositionId::new("P-PURGE-SOURCE");
    let destination_id = PositionId::new("P-PURGE-DESTINATION");
    let entry_id = ClientOrderId::new("O-PURGE-ENTRY");
    let reversal_id = ClientOrderId::new("O-PURGE-REVERSAL");
    let entry = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(entry_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let entry = TestOrderStubs::make_accepted_order(&entry);
    cache.add_order(entry.clone(), None, None, false).unwrap();

    let OrderEventAny::Filled(entry_fill) = OrderFilledTestBuilder::new(&entry, instrument)
        .trade_id(TradeId::new("T-PURGE-ENTRY"))
        .position_id(source_id)
        .build()
    else {
        unreachable!();
    };

    cache
        .update_order(&OrderEventAny::Filled(entry_fill.clone()))
        .unwrap();
    let source = Position::new(instrument, entry_fill);
    cache.add_position(&source, OmsType::Hedging).unwrap();

    let mut reversal = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(reversal_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(200_000))
        .build();
    let accepted = TestOrderEventStubs::accepted(
        &reversal,
        source.account_id,
        VenueOrderId::new("V-PURGE-REVERSAL"),
    );
    reversal.apply(accepted).unwrap();
    cache
        .add_order(reversal.clone(), Some(source_id), None, false)
        .unwrap();

    if pre_flip_qty != 0 {
        let OrderEventAny::Filled(fill) = OrderFilledTestBuilder::new(&reversal, instrument)
            .trade_id(TradeId::new("T-PURGE-PRE-FLIP"))
            .position_id(source_id)
            .last_qty(Quantity::from(pre_flip_qty))
            .build()
        else {
            unreachable!();
        };

        reversal = cache
            .update_order(&OrderEventAny::Filled(fill.clone()))
            .unwrap();
        cache.update_position_from_fill(source_id, &fill).unwrap();
    }

    let OrderEventAny::Filled(flip_fill) = OrderFilledTestBuilder::new(&reversal, instrument)
        .trade_id(TradeId::new("T-PURGE-REVERSAL"))
        .position_id(source_id)
        .last_qty(Quantity::from(150_000 - pre_flip_qty))
        .build()
    else {
        unreachable!();
    };

    reversal = cache
        .update_order(&OrderEventAny::Filled(flip_fill.clone()))
        .unwrap();
    let source_qty = cache.position_ref(&source_id).unwrap().quantity;
    let (closing, opening) = flip_fill
        .split_for_position_flip(source_qty, Some(destination_id), UUID4::new())
        .unwrap();
    cache
        .update_position_from_fill(source_id, &closing)
        .unwrap();
    let destination = Position::new(instrument, opening);
    cache.add_position(&destination, OmsType::Hedging).unwrap();

    if fill_remainder {
        let OrderEventAny::Filled(remainder) = OrderFilledTestBuilder::new(&reversal, instrument)
            .trade_id(TradeId::new("T-PURGE-REMAINDER"))
            .position_id(destination_id)
            .last_qty(Quantity::from(50_000))
            .build()
        else {
            unreachable!();
        };

        cache
            .update_order(&OrderEventAny::Filled(remainder.clone()))
            .unwrap();
        cache
            .update_position_from_fill(destination_id, &remainder)
            .unwrap();
    }

    assert!(cache.is_position_closed(&source_id));
    assert!(cache.is_position_open(&destination_id));
    assert_eq!(cache.position_id(&reversal_id), Some(&destination_id));
    assert_eq!(
        cache.hedging_flip_position_ids(reversal_id).unwrap(),
        Some([source_id, destination_id]),
    );
    (source_id, destination_id, entry_id, reversal_id)
}

#[rstest]
fn test_purge_order_cleans_command_position_link() {
    let mut cache = Cache::default();
    let position_id = PositionId::new("P-COMMAND");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    assert!(order.position_id().is_none());
    cache
        .add_order(order, Some(position_id), None, false)
        .unwrap();

    cache.purge_order(client_order_id, false).unwrap();

    assert!(cache.orders_for_position(&position_id).is_empty());
}

#[rstest]
fn test_purge_order_removes_historical_venue_order_ids() {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let account_id = AccountId::new("SIM-001");
    let original_venue_order_id = VenueOrderId::new("V-ORIGINAL");
    let updated_venue_order_id = VenueOrderId::new("V-UPDATED");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    update_order_with_event(&mut cache, &mut order, submitted);
    let accepted = TestOrderEventStubs::accepted(&order, account_id, original_venue_order_id);
    update_order_with_event(&mut cache, &mut order, accepted);
    let updated = build_order_updated(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        order.quantity(),
        Some(updated_venue_order_id),
        Some(account_id),
        order.price(),
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Updated(updated));
    let canceled = build_order_canceled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        Some(updated_venue_order_id),
        Some(account_id),
    );
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Canceled(canceled));

    cache.purge_order(client_order_id, false).unwrap();

    assert!(cache.client_order_id(&original_venue_order_id).is_none());
    assert!(cache.client_order_id(&updated_venue_order_id).is_none());
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_order_removes_reconciliation_registered_alias() {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let account_id = AccountId::new("SIM-001");
    let current_venue_order_id = VenueOrderId::new("V-CURRENT");
    let reported_venue_order_id = VenueOrderId::new("V-REPORTED");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    update_order_with_event(&mut cache, &mut order, submitted);
    let accepted = TestOrderEventStubs::accepted(&order, account_id, current_venue_order_id);
    update_order_with_event(&mut cache, &mut order, accepted);

    // Mass status reports a superseded generation the order never applied an event for.
    cache
        .index_venue_order_id(&client_order_id, &reported_venue_order_id)
        .unwrap();

    let canceled = build_order_canceled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        Some(current_venue_order_id),
        Some(account_id),
    );
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Canceled(canceled));

    cache.purge_order(client_order_id, false).unwrap();

    assert!(cache.client_order_id(&current_venue_order_id).is_none());
    assert!(cache.client_order_id(&reported_venue_order_id).is_none());
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_order_preserves_rebound_historical_venue_order_id() {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let account_id = AccountId::new("SIM-001");
    let historical_venue_order_id = VenueOrderId::new("V-HISTORICAL");
    let current_venue_order_id = VenueOrderId::new("V-CURRENT");
    let mut former_owner = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let former_owner_id = former_owner.client_order_id();
    cache
        .add_order(former_owner.clone(), None, None, false)
        .unwrap();
    let submitted = TestOrderEventStubs::submitted(&former_owner, account_id);
    update_order_with_event(&mut cache, &mut former_owner, submitted);
    let accepted =
        TestOrderEventStubs::accepted(&former_owner, account_id, historical_venue_order_id);
    update_order_with_event(&mut cache, &mut former_owner, accepted);
    let updated = build_order_updated(
        former_owner.trader_id(),
        former_owner.strategy_id(),
        former_owner.instrument_id(),
        former_owner_id,
        former_owner.quantity(),
        Some(current_venue_order_id),
        Some(account_id),
        former_owner.price(),
        None,
        None,
    );
    update_order_with_event(
        &mut cache,
        &mut former_owner,
        OrderEventAny::Updated(updated),
    );
    let canceled = build_order_canceled(
        former_owner.trader_id(),
        former_owner.strategy_id(),
        former_owner.instrument_id(),
        former_owner_id,
        Some(current_venue_order_id),
        Some(account_id),
    );
    update_order_with_event(
        &mut cache,
        &mut former_owner,
        OrderEventAny::Canceled(canceled),
    );

    let rebound_owner = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-REBOUND"))
        .build();
    let rebound_owner_id = rebound_owner.client_order_id();
    cache.add_order(rebound_owner, None, None, false).unwrap();
    cache
        .index
        .venue_order_ids
        .insert(historical_venue_order_id, rebound_owner_id);
    cache
        .index
        .client_order_ids
        .insert(rebound_owner_id, historical_venue_order_id);

    cache.purge_order(former_owner_id, false).unwrap();

    assert_eq!(
        cache.client_order_id(&historical_venue_order_id),
        Some(&rebound_owner_id)
    );
}

#[rstest]
fn test_purge_order_cleans_last_speculative_position_metadata() {
    let mut cache = Cache::default();
    let position_id = PositionId::new("P-SPECULATIVE");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    let strategy_id = order.strategy_id();
    let venue = order.instrument_id().venue;
    cache
        .add_order(order, Some(position_id), None, false)
        .unwrap();

    cache.purge_order(client_order_id, false).unwrap();

    assert!(!cache.index.position_orders.contains_key(&position_id));
    assert!(!cache.index.position_strategy.contains_key(&position_id));
    assert!(
        !cache
            .index
            .strategy_positions
            .get(&strategy_id)
            .is_some_and(|positions| positions.contains(&position_id))
    );
    assert!(
        !cache
            .index
            .venue_positions
            .get(&venue)
            .is_some_and(|positions| positions.contains(&position_id))
    );
}

#[rstest]
fn test_purge_order_keeps_empty_bucket_for_real_position() {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let position_id = PositionId::new("P-REAL");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    let strategy_id = order.strategy_id();
    cache
        .add_order(order.clone(), Some(position_id), None, false)
        .unwrap();
    let filled = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-REAL")),
        Some(position_id),
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, filled.into());
    cache.add_position(&position, OmsType::Netting).unwrap();

    cache.purge_order(client_order_id, false).unwrap();

    assert!(
        cache
            .index
            .position_orders
            .get(&position_id)
            .is_some_and(|orders| orders.is_empty())
    );
    assert_eq!(
        cache.index.position_strategy.get(&position_id),
        Some(&strategy_id)
    );
    assert!(
        cache
            .index
            .strategy_orders
            .get(&strategy_id)
            .is_some_and(|orders| orders.is_empty())
    );
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_position_retires_empty_order_companion_buckets() {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let instrument_id = instrument.id();
    let position_id = PositionId::new("P-COMPANION-BUCKETS");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    let strategy_id = order.strategy_id();
    cache
        .add_order(order.clone(), Some(position_id), None, false)
        .unwrap();
    let filled = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-COMPANION-OPEN")),
        Some(position_id),
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );
    let mut position = Position::new(&instrument, filled.into());
    cache.add_position(&position, OmsType::Netting).unwrap();

    let closing_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-COMPANION-CLOSE"))
        .build();
    let closing_fill = TestOrderEventStubs::filled(
        &closing_order,
        &instrument,
        Some(TradeId::new("T-COMPANION-CLOSE")),
        Some(position_id),
        Some(Price::from("1.00010")),
        None,
        None,
        None,
        None,
        None,
    );
    position.apply(&closing_fill.into());
    cache.update_position(&position).unwrap();
    assert!(position.is_closed());

    cache.purge_order(client_order_id, false).unwrap();
    assert!(
        cache
            .index
            .instrument_orders
            .get(&instrument_id)
            .is_some_and(|orders| orders.is_empty())
    );
    assert!(
        cache
            .index
            .strategy_orders
            .get(&strategy_id)
            .is_some_and(|orders| orders.is_empty())
    );

    cache.purge_position(position_id, false).unwrap();

    assert!(!cache.index.instrument_orders.contains_key(&instrument_id));
    assert!(!cache.index.strategy_orders.contains_key(&strategy_id));
    assert!(!cache.index.strategies.contains(&strategy_id));
}

#[rstest]
fn test_purge_order_cleans_object_position_id_without_forward_entry() {
    let mut cache = Cache::default();
    let position_id = PositionId::new("P-OBJECT-ONLY");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache
        .add_order(order, Some(position_id), None, false)
        .unwrap();
    cache
        .order_mut(&client_order_id)
        .unwrap()
        .set_position_id(Some(position_id));
    cache.index.order_position.remove(&client_order_id);

    cache.purge_order(client_order_id, false).unwrap();

    assert!(!cache.index.position_orders.contains_key(&position_id));
    assert!(!cache.index.position_strategy.contains_key(&position_id));
}

#[rstest]
fn test_purge_order_cleans_current_object_venue_id_without_other_sources() {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let account_id = AccountId::new("SIM-001");
    let venue_order_id = VenueOrderId::new("V-OBJECT-ONLY");
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    update_order_with_event(&mut cache, &mut order, submitted);
    let filled = build_order_filled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        venue_order_id,
        account_id,
        TradeId::new("T-OBJECT-ONLY"),
        order.order_side(),
        order.order_type(),
        order.quantity(),
        Price::from("1.00001"),
        instrument.quote_currency(),
        LiquiditySide::Maker,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Filled(filled));
    assert!(order.venue_order_ids().is_empty());
    cache.index.client_order_ids.remove(&client_order_id);

    cache.purge_order(client_order_id, false).unwrap();

    assert!(cache.client_order_id(&venue_order_id).is_none());
}

#[rstest]
fn test_purge_order_cleans_index_only_forward_venue_id() {
    let mut cache = Cache::default();
    let venue_order_id = VenueOrderId::new("V-INDEX-ONLY");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    assert!(order.venue_order_id().is_none());
    cache.add_order(order, None, None, false).unwrap();
    cache
        .index
        .client_order_ids
        .insert(client_order_id, venue_order_id);
    cache
        .index
        .venue_order_ids
        .insert(venue_order_id, client_order_id);

    cache.purge_order(client_order_id, false).unwrap();

    assert!(cache.client_order_id(&venue_order_id).is_none());
}

#[rstest]
fn test_purge_order_does_not_manufacture_missing_real_position_bucket() {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let position_id = PositionId::new("P-REAL-MISSING-BUCKET");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache
        .add_order(order.clone(), Some(position_id), None, false)
        .unwrap();
    let filled = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-REAL-MISSING-BUCKET")),
        Some(position_id),
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, filled.into());
    cache.add_position(&position, OmsType::Netting).unwrap();
    cache.index.position_orders.remove(&position_id);

    cache.purge_order(client_order_id, false).unwrap();

    assert!(!cache.index.position_orders.contains_key(&position_id));
}

#[rstest]
fn test_purge_order_preserves_speculative_metadata_when_reverse_bucket_is_missing() {
    let mut cache = Cache::default();
    let position_id = PositionId::new("P-SPECULATIVE-SHARED");
    let first_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-SPECULATIVE-FIRST"))
        .build();
    let second_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-SPECULATIVE-SECOND"))
        .build();
    let first_order_id = first_order.client_order_id();
    let second_order_id = second_order.client_order_id();
    let strategy_id = first_order.strategy_id();
    let venue = first_order.instrument_id().venue;
    cache
        .add_order(first_order, Some(position_id), None, false)
        .unwrap();
    cache
        .add_order(second_order, Some(position_id), None, false)
        .unwrap();
    cache.index.position_orders.remove(&position_id);

    cache.purge_order(first_order_id, false).unwrap();

    assert_eq!(
        cache.index.order_position.get(&second_order_id),
        Some(&position_id)
    );
    assert_eq!(
        cache.index.position_strategy.get(&position_id),
        Some(&strategy_id)
    );
    assert!(
        cache
            .index
            .strategy_positions
            .get(&strategy_id)
            .is_some_and(|positions| positions.contains(&position_id))
    );
    assert!(
        cache
            .index
            .venue_positions
            .get(&venue)
            .is_some_and(|positions| positions.contains(&position_id))
    );
}

#[rstest]
fn test_purge_order_preserves_exec_algorithm_when_reverse_bucket_is_missing() {
    let mut cache = Cache::default();
    let exec_algorithm_id = ExecAlgorithmId::new("TWAP");
    let first_order_id = ClientOrderId::new("O-EXEC-FIRST");
    let first_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .client_order_id(first_order_id)
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(first_order_id)
        .build();
    let second_order_id = ClientOrderId::new("O-EXEC-SECOND");
    let second_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .client_order_id(second_order_id)
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(second_order_id)
        .build();
    cache.add_order(first_order, None, None, false).unwrap();
    cache.add_order(second_order, None, None, false).unwrap();
    cache.index.exec_algorithm_orders.remove(&exec_algorithm_id);

    cache.purge_order(first_order_id, false).unwrap();

    assert!(cache.order_exists(&second_order_id));
    assert!(cache.index.exec_algorithms.contains(&exec_algorithm_id));
}

#[rstest]
fn test_purge_order_retires_last_strategy_and_exec_algorithm() {
    let mut cache = Cache::default();
    let strategy_id = StrategyId::new("S-PURGE");
    let exec_algorithm_id = ExecAlgorithmId::new("TWAP");
    let client_order_id = ClientOrderId::new("O-EXEC-LAST");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .client_order_id(client_order_id)
        .strategy_id(strategy_id)
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(client_order_id)
        .build();
    cache.add_order(order, None, None, false).unwrap();

    cache.purge_order(client_order_id, false).unwrap();

    assert!(!cache.index.strategies.contains(&strategy_id));
    assert!(!cache.index.exec_algorithms.contains(&exec_algorithm_id));
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_open_order_skips_purge() {
    // Test that attempting to purge an open order is prevented by the guard
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);

    // Create and accept an order to make it open
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    update_order_with_event(&mut cache, &mut order, submitted);

    let accepted = OrderEventAny::Accepted(OrderAccepted::default());
    update_order_with_event(&mut cache, &mut order, accepted);

    // Verify order is open
    assert!(order.is_open());
    assert!(cache.order_exists(&client_order_id));
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);

    // Attempt to purge the open order - should be prevented by guard
    cache.purge_order(client_order_id, false).unwrap();

    // Verify the order still exists (guard prevented purge)
    assert!(cache.order_exists(&client_order_id));
    assert_eq!(cache.orders_total_count(None, None, None, None, None), 1);
    assert!(cache.order_exists(&client_order_id));
}

#[rstest]
fn test_purge_open_order_retains_venue_order_id_aliases() {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let account_id = AccountId::new("SIM-001");
    let venue_order_id = VenueOrderId::new("V-OPEN");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    update_order_with_event(&mut cache, &mut order, submitted);
    let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
    update_order_with_event(&mut cache, &mut order, accepted);
    assert!(order.is_open());

    cache.purge_order(client_order_id, false).unwrap();

    // The guard skipped the purge, so both index directions must survive intact.
    assert!(cache.order_exists(&client_order_id));
    assert_eq!(
        cache.venue_order_id(&client_order_id),
        Some(&venue_order_id)
    );
    assert_eq!(
        cache.client_order_id(&venue_order_id),
        Some(&client_order_id)
    );
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_position() {
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);

    // Create an order and fill to generate a position
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        Some(PositionId::new("P-123456")),
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );

    let mut position = Position::new(&audusd_sim, filled.into());
    let position_id = position.id;
    let opening_order_id = order.client_order_id();
    cache.add_order(order, None, None, false).unwrap();

    // Add position to cache
    cache.add_position(&position, OmsType::Netting).unwrap();

    // Verify the position exists and is open
    assert!(cache.position_exists(&position_id));
    assert!(position.is_open());
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);

    // Close the position first (create a closing order and fill)
    let order_close = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-2"))
        .build();

    let filled_close = TestOrderEventStubs::filled(
        &order_close,
        &audusd_sim,
        Some(TradeId::new("T-2")),
        Some(position_id),
        Some(Price::from("1.00010")),
        None,
        None,
        None,
        None,
        None,
    );

    let closing_order_id = order_close.client_order_id();
    cache
        .add_order(order_close, Some(position_id), None, false)
        .unwrap();
    position.apply(&filled_close.into());
    cache.update_position(&position).unwrap();

    // Verify position is now closed
    assert!(position.is_closed());

    assert_eq!(
        cache.index.order_position.get(&opening_order_id),
        Some(&position_id)
    );
    assert_eq!(
        cache.index.order_position.get(&closing_order_id),
        Some(&position_id)
    );

    let retired = cache.positions.get(&position_id).unwrap().downgrade();

    // Purge the position
    cache.purge_position(position_id, false).unwrap();

    // Verify the position is gone
    assert!(!cache.position_exists(&position_id));
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 0);
    assert!(cache.order_exists(&opening_order_id));
    assert!(cache.order_exists(&closing_order_id));
    assert!(!cache.index.order_position.contains_key(&opening_order_id));
    assert!(!cache.index.order_position.contains_key(&closing_order_id));
    assert!(cache.check_integrity());
    assert!(retired.upgrade().is_none());
}

#[rstest]
fn test_purge_missing_position_preserves_prefill_order_assignment(
    audusd_sim: CurrencyPair,
    #[values(false, true)] persist: bool,
) {
    let position_id = PositionId::new("P-ASSIGNED-BEFORE-FILL");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .quantity(Quantity::from(25_000))
        .build();
    let order = TestOrderStubs::make_accepted_order(&order);
    let order_id = order.client_order_id();
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    database.orders.insert(order_id, order.clone());
    database.order_positions.insert(order_id, position_id);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    cache
        .add_order(order, Some(position_id), None, false)
        .unwrap();
    assert_eq!(cache.position_id(&order_id), Some(&position_id));
    assert!(!cache.position_exists(&position_id));

    cache.purge_position(position_id, persist).unwrap();

    assert_eq!(cache.position_id(&order_id), Some(&position_id));
    assert_eq!(
        order_id_set(&cache.orders_for_position(&position_id)),
        AHashSet::from([order_id]),
    );
    assert!(calls.lock().position_deletes.is_empty());
    assert!(cache.check_integrity());

    futures::executor::block_on(cache.reload()).unwrap();
    cache.build_index();

    assert!(!cache.position_exists(&position_id));
    assert_eq!(cache.position_id(&order_id), Some(&position_id));
    assert_eq!(
        order_id_set(&cache.orders_for_position(&position_id)),
        AHashSet::from([order_id]),
    );
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_rebuild_drops_stale_backing_link_for_filled_order(audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let mut cache = Cache::default();
    let (source_id, _, entry_id, _) = cache_hedging_reversal(&mut cache, &instrument, 0, false);
    let entry = cache.order_owned(&entry_id).unwrap();
    assert_eq!(entry.position_id(), Some(source_id));
    assert_eq!(entry.filled_qty(), Quantity::from(100_000));

    let database = SnapshotBlobTestDatabase {
        orders: AHashMap::from([(entry_id, entry)]),
        order_positions: AHashMap::from([(entry_id, source_id)]),
        ..Default::default()
    };

    cache.set_database(Box::new(database));
    futures::executor::block_on(cache.reload()).unwrap();
    assert!(!cache.position_exists(&source_id));
    assert_eq!(cache.position_id(&entry_id), Some(&source_id));

    cache.build_index();

    assert_eq!(cache.position_id(&entry_id), None);
    assert!(cache.orders_for_position(&source_id).is_empty());
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_position_removes_reloaded_forward_link(audusd_sim: CurrencyPair) {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let position_id = closed_position_in_cache(&mut cache, &instrument, "P-RELOAD-PURGE");
    let order_id = ClientOrderId::new("O-RELOAD-PENDING");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(order_id)
        .quantity(Quantity::from(25_000))
        .build();

    let database = SnapshotBlobTestDatabase {
        orders: AHashMap::from([(order_id, order)]),
        order_positions: AHashMap::from([(order_id, position_id)]),
        ..Default::default()
    };

    cache.set_database(Box::new(database));
    futures::executor::block_on(cache.cache_orders()).unwrap();

    assert_eq!(cache.position_id(&order_id), Some(&position_id));
    assert!(!cache.index.position_orders[&position_id].contains(&order_id));

    cache.purge_position(position_id, false).unwrap();

    assert_eq!(cache.position_id(&order_id), None);
    cache.build_index();
    assert_eq!(cache.position_id(&order_id), None);
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_open_position_skips_purge() {
    // Test that attempting to purge an open position is prevented by the guard
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);

    // Create an order and fill to generate an open position
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        Some(PositionId::new("P-123456")),
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );

    let position = Position::new(&audusd_sim, filled.into());
    let position_id = position.id;

    cache.add_position(&position, OmsType::Netting).unwrap();

    // Verify position is open
    assert!(position.is_open());
    assert!(cache.position_exists(&position_id));
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
    assert_eq!(position.event_count(), 1);

    // Attempt to purge the open position - should be prevented by guard
    cache.purge_position(position_id, false).unwrap();

    // Verify the position still exists (guard prevented purge)
    assert!(cache.position_exists(&position_id));
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
    assert!(cache.position(&position_id).is_some());
    // Verify events are preserved
    assert_eq!(cache.position(&position_id).unwrap().event_count(), 1);
}

#[rstest]
fn test_purge_instrument_removes_market_data_and_preserves_history() {
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument_id = audusd_sim.id;
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);

    cache.add_instrument(instrument.clone()).unwrap();

    // Populate every cache-owned per-instrument map so we can confirm each one is
    // cleaned up by the purge.
    let quote = QuoteTick {
        instrument_id,
        ..QuoteTick::default()
    };

    cache.add_quote(quote).unwrap();

    let trade = TradeTick {
        instrument_id,
        ..TradeTick::default()
    };

    cache.add_trade(trade).unwrap();

    let bar_type = BarType::from(format!("{instrument_id}-1-MINUTE-LAST-EXTERNAL").as_str());

    let bar = Bar {
        bar_type,
        ..Bar::default()
    };

    cache.add_bar(bar).unwrap();

    let order_book = OrderBook::new(instrument_id, BookType::L2_MBP);
    cache.add_order_book(order_book).unwrap();

    let mark_price = MarkPriceUpdate::new(
        instrument_id,
        Price::from("1.00000"),
        UnixNanos::from(5),
        UnixNanos::from(10),
    );

    cache.add_mark_price(mark_price).unwrap();

    let index_price = IndexPriceUpdate::new(
        instrument_id,
        Price::from("1.00000"),
        UnixNanos::from(5),
        UnixNanos::from(10),
    );

    cache.add_index_price(index_price).unwrap();

    let funding_rate = FundingRateUpdate::new(
        instrument_id,
        "0.0001".parse().unwrap(),
        None,
        None,
        UnixNanos::from(5),
        UnixNanos::from(10),
    );

    cache.add_funding_rate(funding_rate).unwrap();

    let status = InstrumentStatus::new(
        instrument_id,
        MarketStatusAction::Trading,
        UnixNanos::from(5),
        UnixNanos::from(10),
        None,
        None,
        Some(true),
        Some(true),
        None,
    );

    cache.add_instrument_status(status).unwrap();

    let close = instrument_close_with_ts(instrument_id, 10);
    cache.add_instrument_close(close).unwrap();

    // Add a fully filled order and its filled-then-closed position so every associated
    // order is in `orders_closed` and every position is in `positions_closed`.
    let mut order_open = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let position_id = PositionId::new("P-PURGE-1");
    let account_id = AccountId::new("SIM-001");
    cache
        .add_order(order_open.clone(), None, None, false)
        .unwrap();
    let submitted_open = TestOrderEventStubs::submitted(&order_open, account_id);
    update_order_with_event(&mut cache, &mut order_open, submitted_open);
    let accepted_open =
        TestOrderEventStubs::accepted(&order_open, account_id, VenueOrderId::new("V-1"));
    update_order_with_event(&mut cache, &mut order_open, accepted_open);
    let filled_open = TestOrderEventStubs::filled(
        &order_open,
        &instrument,
        Some(TradeId::new("T-1")),
        Some(position_id),
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order_open, filled_open.clone());
    assert!(order_open.is_closed());

    let mut position = Position::new(&instrument, filled_open.into());
    cache.add_position(&position, OmsType::Netting).unwrap();

    let mut order_close = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-2"))
        .build();
    cache
        .add_order(order_close.clone(), Some(position_id), None, false)
        .unwrap();
    let submitted_close = TestOrderEventStubs::submitted(&order_close, account_id);
    update_order_with_event(&mut cache, &mut order_close, submitted_close);
    let accepted_close =
        TestOrderEventStubs::accepted(&order_close, account_id, VenueOrderId::new("V-2"));
    update_order_with_event(&mut cache, &mut order_close, accepted_close);
    let filled_close = TestOrderEventStubs::filled(
        &order_close,
        &instrument,
        Some(TradeId::new("T-2")),
        Some(position_id),
        Some(Price::from("1.00010")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order_close, filled_close.clone());
    assert!(order_close.is_closed());

    position.apply(&filled_close.into());
    cache.update_position(&position).unwrap();
    assert!(position.is_closed());

    assert!(cache.instrument(&instrument_id).is_some());
    assert!(cache.has_quotes(&instrument_id));
    assert!(cache.has_trades(&instrument_id));
    assert!(cache.has_bars(&bar_type));
    assert!(cache.order_book(&instrument_id).is_some());
    assert!(cache.mark_price(&instrument_id).is_some());
    assert!(cache.index_price(&instrument_id).is_some());
    assert!(cache.funding_rate(&instrument_id).is_some());
    assert!(cache.instrument_status(&instrument_id).is_some());
    assert_eq!(cache.instrument_close(&instrument_id), Some(&close));

    cache.purge_instrument(instrument_id);

    assert!(cache.instrument(&instrument_id).is_none());
    assert!(!cache.has_quotes(&instrument_id));
    assert!(!cache.has_trades(&instrument_id));
    assert!(!cache.has_bars(&bar_type));
    assert!(cache.order_book(&instrument_id).is_none());
    assert!(cache.mark_price(&instrument_id).is_none());
    assert!(cache.index_price(&instrument_id).is_none());
    assert!(cache.funding_rate(&instrument_id).is_none());
    assert!(cache.instrument_status(&instrument_id).is_none());
    assert!(cache.instrument_close(&instrument_id).is_none());

    {
        let orders = cache.orders(None, Some(&instrument_id), None, None, None);
        let positions = cache.positions(None, Some(&instrument_id), None, None, None);
        assert_eq!(orders.len(), 2);
        assert_eq!(positions.len(), 1);
    }

    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_instrument_when_not_in_cache_is_noop() {
    let mut cache = Cache::default();
    let instrument_id = InstrumentId::from("AUD/USD.SIM");

    cache.purge_instrument(instrument_id);

    assert!(cache.instrument(&instrument_id).is_none());
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_instrument_refuses_when_orders_open() {
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument_id = audusd_sim.id;
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);

    cache.add_instrument(instrument).unwrap();

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    cache.add_order(order.clone(), None, None, false).unwrap();

    update_order_with_event(
        &mut cache,
        &mut order,
        OrderEventAny::Submitted(OrderSubmitted::default()),
    );
    update_order_with_event(
        &mut cache,
        &mut order,
        OrderEventAny::Accepted(OrderAccepted::default()),
    );
    assert!(order.is_open());
    let custom = stub_custom_data(1, 11, None, Some(instrument_id.to_string()));
    cache.add_custom_data(custom.clone());

    cache.purge_instrument(instrument_id);

    assert!(cache.instrument(&instrument_id).is_some());
    assert_eq!(cache.custom_data(&custom.data_type), Some(&custom));
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_instrument_skip_order_guard_allows_orders_open() {
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument_id = audusd_sim.id;
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);

    cache.add_instrument(instrument).unwrap();

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    cache.add_order(order.clone(), None, None, false).unwrap();

    update_order_with_event(
        &mut cache,
        &mut order,
        OrderEventAny::Submitted(OrderSubmitted::default()),
    );
    update_order_with_event(
        &mut cache,
        &mut order,
        OrderEventAny::Accepted(OrderAccepted::default()),
    );
    assert!(order.is_open());

    cache.purge_instrument_skip_order_guard(instrument_id);

    assert!(cache.instrument(&instrument_id).is_none());
    assert!(cache.has_orders_open(None, Some(&instrument_id), None, None, None));
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_instrument_refuses_when_orders_initialized_but_not_open() {
    // Regression: orders in non-terminal states like INITIALIZED/SUBMITTED are not in
    // `orders_open`, but purging would still leave them dangling without an instrument.
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument_id = audusd_sim.id;
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);

    cache.add_instrument(instrument).unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    cache.add_order(order.clone(), None, None, false).unwrap();

    assert!(!order.is_open());
    assert!(!order.is_closed());

    cache.purge_instrument(instrument_id);

    assert!(cache.instrument(&instrument_id).is_some());
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_instrument_refuses_when_positions_open() {
    // Take the order through to FILLED so the order guard passes; the position remains
    // open and must be the reason the purge is refused.
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument_id = audusd_sim.id;
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);

    cache.add_instrument(instrument.clone()).unwrap();

    let position_id = PositionId::new("P-OPEN-1");
    let account_id = AccountId::new("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    cache
        .add_order(order.clone(), Some(position_id), None, false)
        .unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    update_order_with_event(&mut cache, &mut order, submitted);
    let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::new("V-1"));
    update_order_with_event(&mut cache, &mut order, accepted);
    let filled = TestOrderEventStubs::filled(
        &order,
        &instrument,
        None,
        Some(position_id),
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order, filled.clone());
    assert!(order.is_closed());

    let position = Position::new(&instrument, filled.into());
    cache.add_position(&position, OmsType::Netting).unwrap();
    assert!(position.is_open());

    cache.purge_instrument(instrument_id);

    assert!(cache.instrument(&instrument_id).is_some());
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_instrument_clears_synthetic_only() {
    // Synthetic instruments share the InstrumentId space; the absence guard checks both
    // `instruments` and `synthetics`, so a synthetic-only entry must be purgeable.
    let mut cache = Cache::default();
    let synth = SyntheticInstrument::default();
    let instrument_id = synth.id;
    cache.add_synthetic(synth).unwrap();

    assert!(cache.synthetic(&instrument_id).is_some());

    assert_eq!(cache.synthetics_revision(), 1);
    cache.purge_instrument(instrument_id);

    assert!(cache.synthetic(&instrument_id).is_none());
    assert_eq!(cache.synthetics_revision(), 2);
    assert!(cache.check_integrity());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_purge_instrument_clears_defi_pools_and_profilers(
    test_pool: Pool,
    test_pool_profiler: PoolProfiler,
) {
    let mut cache = Cache::default();
    let instrument_id = test_pool.instrument_id;
    cache.add_pool(test_pool).unwrap();
    cache.add_pool_profiler(test_pool_profiler).unwrap();

    assert!(cache.pool(&instrument_id).is_some());
    assert!(cache.pool_profiler(&instrument_id).is_some());

    cache.purge_instrument(instrument_id);

    assert!(cache.pool(&instrument_id).is_none());
    assert!(cache.pool_profiler(&instrument_id).is_none());
    assert!(cache.check_integrity());
}

#[rstest]
fn test_purge_closed_positions_does_not_purge_reopened_position() {
    // Create a position that goes FLAT then reopens
    // This test verifies the fix for the race condition where positions that were
    // previously closed but later reopened were incorrectly purged

    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);

    // Create initial buy order to open position
    let order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    // Fill the buy order to open LONG position
    let fill1 = TestOrderEventStubs::filled(
        &order1,
        &audusd_sim,
        Some(TradeId::new("T-1")),            // trade_id
        Some(PositionId::new("P-1")),         // position_id
        Some(Price::from("1.00000")),         // last_px
        None,                                 // last_qty
        None,                                 // liquidity_side
        None,                                 // commission
        Some(UnixNanos::from(1_000_000_000)), // ts_filled_ns
        None,                                 // account_id
    );

    let mut position = Position::new(&audusd_sim, fill1.into());
    let position_id = position.id;

    // Add position to cache
    cache.add_position(&position, OmsType::Netting).unwrap();
    cache.update_position(&position).unwrap();

    // Verify position is LONG
    assert!(position.is_long());
    assert!(!position.is_closed());
    assert!(cache.is_position_open(&position_id));

    // Create sell order to close position (make it FLAT)
    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();

    // Fill the sell order to close position (FLAT)
    let fill2 = TestOrderEventStubs::filled(
        &order2,
        &audusd_sim,
        Some(TradeId::new("T-2")),            // trade_id
        Some(position_id),                    // position_id
        Some(Price::from("1.00010")),         // last_px
        None,                                 // last_qty
        None,                                 // liquidity_side
        None,                                 // commission
        Some(UnixNanos::from(2_000_000_000)), // ts_filled_ns
        None,                                 // account_id
    );

    position.apply(&fill2.into());
    cache.update_position(&position).unwrap();

    // Verify position is now FLAT (closed)
    assert_eq!(position.side, PositionSide::Flat);
    assert!(position.is_closed());
    assert!(position.ts_closed.is_some());
    let ts_closed_original = position.ts_closed.unwrap();
    assert!(cache.is_position_closed(&position_id));

    // Create another buy order to REOPEN the position
    let order3 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(50_000))
        .build();

    // Fill the buy order to reopen position (LONG again)
    let fill3 = TestOrderEventStubs::filled(
        &order3,
        &audusd_sim,
        Some(TradeId::new("T-3")),            // trade_id
        Some(position_id),                    // position_id
        Some(Price::from("1.00020")),         // last_px
        None,                                 // last_qty
        None,                                 // liquidity_side
        None,                                 // commission
        Some(UnixNanos::from(3_000_000_000)), // ts_filled_ns
        None,                                 // account_id
    );

    position.apply(&fill3.into());
    cache.update_position(&position).unwrap();

    // Verify position is LONG again (reopened)
    assert!(position.is_long());
    assert!(!position.is_closed());
    assert_eq!(position.ts_closed, None); // Close timestamp should be reset
    assert!(cache.is_position_open(&position_id));

    // Attempt to purge closed positions
    // This should NOT purge our position even though it was closed before,
    // because it's currently OPEN
    // Use a timestamp far in the future to ensure any old ts_closed would trigger purge
    cache
        .purge_closed_positions(
            UnixNanos::from(ts_closed_original.as_u64() + 1_000_000_000_000),
            0, // No buffer
            false,
        )
        .unwrap();

    // Position should still exist because it's currently OPEN
    assert!(cache.position_exists(&position_id));
    assert!(cache.position(&position_id).is_some());
    assert!(cache.is_position_open(&position_id));
    assert!(!cache.is_position_closed(&position_id));
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
    assert_eq!(cache.positions_open_count(None, None, None, None, None), 1);
    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        0
    );
}

#[rstest]
fn test_purge_order_cleans_up_strategy_orders_index() {
    // Regression test for strategy_orders index cleanup bug
    // Verifies that after purging an order, it is removed from the strategy's set
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);

    // Create and add a closed order
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let strategy_id = order.strategy_id();
    let client_order_id = order.client_order_id();

    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    update_order_with_event(&mut cache, &mut order, submitted);

    let accepted = OrderEventAny::Accepted(OrderAccepted::default());
    update_order_with_event(&mut cache, &mut order, accepted);

    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        None,
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order, filled);

    // Verify order is in strategy index
    assert!(cache.index.strategy_orders.contains_key(&strategy_id));
    assert!(
        cache
            .index
            .strategy_orders
            .get(&strategy_id)
            .unwrap()
            .contains(&client_order_id)
    );

    // Purge the order
    cache.purge_order(client_order_id, false).unwrap();

    // Verify order is removed from strategy index
    if let Some(strategy_orders) = cache.index.strategy_orders.get(&strategy_id) {
        assert!(!strategy_orders.contains(&client_order_id));
        // If this was the only order, the strategy key should be removed
        assert!(
            !strategy_orders.is_empty(),
            "Empty strategy_orders set should have been removed"
        );
    }

    // Query orders for strategy should not crash and should not include purged order
    let orders_for_strategy = cache.orders(None, None, Some(&strategy_id), None, None);
    assert!(!orders_contains(&orders_for_strategy, &order));
}

#[rstest]
fn test_purge_order_preserves_absent_strategy_orders_bucket() {
    let mut cache = Cache::default();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim());
    let strategy_id = StrategyId::new("S-SHARED");

    let order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .strategy_id(strategy_id)
        .client_order_id(ClientOrderId::new("O-SHARED-1"))
        .build();
    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .strategy_id(strategy_id)
        .client_order_id(ClientOrderId::new("O-SHARED-2"))
        .build();

    let client_order_id_1 = order1.client_order_id();

    cache.add_order(order1, None, None, false).unwrap();
    cache.add_order(order2, None, None, false).unwrap();

    // The inconsistent state `check_integrity` exists to report: the reverse bucket is
    // missing while two cached orders still use the strategy.
    cache.index.strategy_orders.remove(&strategy_id);

    cache.purge_order(client_order_id_1, false).unwrap();

    assert!(
        cache.index.strategies.contains(&strategy_id),
        "strategy still used by a cached order must not be retired"
    );
    assert!(
        !cache.index.strategy_orders.contains_key(&strategy_id),
        "an absent reverse bucket must be left absent, not fabricated"
    );
    assert!(
        !cache.check_integrity(),
        "the missing reverse bucket must remain reportable"
    );
}

#[rstest]
fn test_purge_order_preserves_absent_instrument_orders_bucket() {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let instrument_id = instrument.id();
    let position_id = PositionId::new("P-ABSENT-INSTRUMENT-BUCKET");

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache
        .add_order(order.clone(), Some(position_id), None, false)
        .unwrap();

    let filled = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-ABSENT-INSTRUMENT-BUCKET")),
        Some(position_id),
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, filled.into());
    cache.add_position(&position, OmsType::Netting).unwrap();

    // The inconsistent state `check_integrity` exists to report: the instrument keeps an
    // open position while its orders bucket has gone missing.
    cache.index.instrument_orders.remove(&instrument_id);

    cache.purge_order(client_order_id, false).unwrap();

    assert!(
        !cache.index.instrument_orders.contains_key(&instrument_id),
        "an absent instrument bucket must be left absent, not fabricated"
    );
    assert!(
        cache
            .index
            .instrument_positions
            .contains_key(&instrument_id),
        "the live position must still be indexed"
    );
    assert!(
        !cache.check_integrity(),
        "the missing instrument bucket must remain reportable"
    );
}

#[rstest]
#[case::live(None)]
#[case::reload_missing_primary(Some(false))]
#[case::reload_with_primary(Some(true))]
fn test_purge_spawn_primary_preserves_child_quantities(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] keep_primary_on_reload: Option<bool>,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let primary_id = ClientOrderId::new("O-SPAWN-PRIMARY");
    let child_id = ClientOrderId::new("O-SPAWN-CHILD");
    let algorithm_id = ExecAlgorithmId::new("TEST");

    let other_child = keep_primary_on_reload.map(|_| {
        (
            ClientOrderId::new("O-SPAWN-OTHER-CHILD"),
            VenueOrderId::new("V-SPAWN-OTHER-CHILD"),
            20_000,
            20_000,
        )
    });

    for (client_order_id, venue_order_id, quantity, filled_qty) in [
        (
            primary_id,
            VenueOrderId::new("V-SPAWN-PRIMARY"),
            50_000,
            50_000,
        ),
        (
            child_id,
            VenueOrderId::new("V-SPAWN-CHILD"),
            120_000,
            30_000,
        ),
    ]
    .into_iter()
    .chain(other_child)
    {
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .exec_algorithm_id(algorithm_id)
            .exec_spawn_id(primary_id)
            .quantity(Quantity::from(quantity))
            .build();
        cache.add_order(order.clone(), None, None, false).unwrap();
        cache
            .update_order(&TestOrderEventStubs::submitted(
                &order,
                AccountId::test_default(),
            ))
            .unwrap();
        let order = cache
            .update_order(&TestOrderEventStubs::accepted(
                &order,
                AccountId::test_default(),
                venue_order_id,
            ))
            .unwrap();
        let fill = OrderFilledTestBuilder::new(&order, &instrument)
            .trade_id(TradeId::new(client_order_id.as_str()))
            .last_qty(Quantity::from(filled_qty))
            .build();
        cache.update_order(&fill).unwrap();
    }

    if let Some(keep_primary) = keep_primary_on_reload {
        let mut orders = AHashMap::from([(child_id, cache.order_owned(&child_id).unwrap())]);
        if keep_primary {
            orders.insert(primary_id, cache.order_owned(&primary_id).unwrap());
        }

        let database = SnapshotBlobTestDatabase {
            orders,
            ..Default::default()
        };

        cache.set_database(Box::new(database));
        futures::executor::block_on(cache.cache_orders()).unwrap();
        assert_eq!(cache.order_ref(&primary_id).is_some(), keep_primary);
    }

    cache.purge_order(primary_id, false).unwrap();

    assert!(!cache.order_exists(&primary_id));
    assert_eq!(
        order_id_set(&cache.orders_for_exec_spawn(&primary_id)),
        AHashSet::from([child_id])
    );
    assert_eq!(
        cache.exec_spawn_total_quantity(&primary_id, false),
        Some(Quantity::from(120_000))
    );
    assert_eq!(
        cache.exec_spawn_total_filled_qty(&primary_id, false),
        Some(Quantity::from(30_000))
    );
    assert_eq!(
        cache.exec_spawn_total_leaves_qty(&primary_id, true),
        Some(Quantity::from(90_000))
    );

    let child = cache.order_owned(&child_id).unwrap();
    cache
        .update_order(&TestOrderEventStubs::canceled(
            &child,
            child.account_id().unwrap(),
            child.venue_order_id(),
        ))
        .unwrap();
    cache.purge_order(child_id, false).unwrap();
    assert!(!cache.index.exec_spawn_orders.contains_key(&primary_id));
    assert!(cache.orders_for_exec_spawn(&primary_id).is_empty());
    assert_eq!(cache.exec_spawn_total_quantity(&primary_id, false), None);
}

#[rstest]
fn test_purge_order_cleans_up_exec_spawn_orders_index() {
    // Regression test for exec_spawn_orders index cleanup bug
    // Verifies that after purging a spawned child order, it is removed from the parent's set
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);

    // Create parent order
    let parent_id = ClientOrderId::new("PARENT-001");

    // Create and add a child order with exec_spawn_id
    let mut child_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .exec_spawn_id(parent_id)
        .build();

    let child_id = child_order.client_order_id();

    cache
        .add_order(child_order.clone(), None, None, false)
        .unwrap();

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    update_order_with_event(&mut cache, &mut child_order, submitted);

    let accepted = OrderEventAny::Accepted(OrderAccepted::default());
    update_order_with_event(&mut cache, &mut child_order, accepted);

    let filled = TestOrderEventStubs::filled(
        &child_order,
        &audusd_sim,
        None,
        None,
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut child_order, filled);

    // Verify child is in parent's spawn set
    assert!(cache.index.exec_spawn_orders.contains_key(&parent_id));
    assert!(
        cache
            .index
            .exec_spawn_orders
            .get(&parent_id)
            .unwrap()
            .contains(&child_id)
    );

    // Purge the child order
    cache.purge_order(child_id, false).unwrap();

    // Verify child is removed from parent's spawn set
    if let Some(spawn_orders) = cache.index.exec_spawn_orders.get(&parent_id) {
        assert!(!spawn_orders.contains(&child_id));
    }

    // Query orders for exec spawn should not crash and should not include purged order
    let orders_for_spawn = cache.orders_for_exec_spawn(&parent_id);
    assert!(!orders_contains(&orders_for_spawn, &child_order));
}

#[rstest]
fn test_purge_order_when_order_not_in_cache_still_cleans_up_indices() {
    // Test that even when order is not in cache, indices are cleaned up using forward mapping
    let mut cache = Cache::default();

    let client_order_id = ClientOrderId::new("O-NOT-IN-CACHE");
    let strategy_id = StrategyId::test_default();

    // Manually add to indices (simulating a corrupted state)
    cache
        .index
        .order_strategy
        .insert(client_order_id, strategy_id);
    cache
        .index
        .strategy_orders
        .entry(strategy_id)
        .or_default()
        .insert(client_order_id);

    // Verify indices are set up
    assert!(cache.index.order_strategy.contains_key(&client_order_id));
    assert!(
        cache
            .index
            .strategy_orders
            .get(&strategy_id)
            .unwrap()
            .contains(&client_order_id)
    );

    // Purge order that doesn't exist
    cache.purge_order(client_order_id, false).unwrap();

    // Verify indices are cleaned up even though order wasn't in cache
    assert!(!cache.index.order_strategy.contains_key(&client_order_id));

    if let Some(strategy_orders) = cache.index.strategy_orders.get(&strategy_id) {
        assert!(!strategy_orders.contains(&client_order_id));
    }
}

#[rstest]
fn test_purge_order_cleans_up_account_orders_index() {
    // Regression test: purging an order must remove it from account_orders index
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let client_order_id = order.client_order_id();
    let account_id = AccountId::new("SIM-001");

    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    update_order_with_event(&mut cache, &mut order, submitted);

    let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::new("V-001"));
    update_order_with_event(&mut cache, &mut order, accepted);

    let filled = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        None,
        None,
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order, filled);

    // Verify order is in account index (populated by update_order)
    assert!(cache.index.account_orders.contains_key(&account_id));
    assert!(
        cache
            .index
            .account_orders
            .get(&account_id)
            .unwrap()
            .contains(&client_order_id)
    );

    cache.purge_order(client_order_id, false).unwrap();

    // Since this was the only order, the account key should be removed entirely
    assert!(!cache.index.account_orders.contains_key(&account_id));

    let orders_for_account = cache.orders(None, None, None, Some(&account_id), None);
    assert!(!orders_contains(&orders_for_account, &order));
}

#[rstest]
fn test_purge_position_cleans_up_account_positions_index() {
    // Regression test: purging a position must remove it from account_positions index
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let account_id = AccountId::new("SIM-001");
    let trade_id = TradeId::new("T-001");

    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    update_order_with_event(&mut cache, &mut order, submitted);

    let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::new("V-001"));
    update_order_with_event(&mut cache, &mut order, accepted);

    let filled = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(trade_id),
        None,
        Some(Price::from("1.00001")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order, filled.clone());

    let position = Position::new(&instrument, filled.into());
    let position_id = position.id;
    cache.add_position(&position, OmsType::Hedging).unwrap();

    // Verify position is in account index (populated by add_position)
    assert!(cache.index.account_positions.contains_key(&account_id));
    assert!(
        cache
            .index
            .account_positions
            .get(&account_id)
            .unwrap()
            .contains(&position_id)
    );

    // Close position so it can be purged (open positions are protected)
    let mut position = cache.position(&position_id).unwrap().clone();
    let close_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-2"))
        .build();

    let close_filled = TestOrderEventStubs::filled(
        &close_order,
        &instrument,
        Some(TradeId::new("T-002")),
        Some(position_id),
        Some(Price::from("1.00002")),
        None,
        None,
        None,
        None,
        None,
    );
    let close_filled: OrderFilled = close_filled.into();
    position.apply(&close_filled);
    cache.update_position(&position).unwrap();

    assert!(position.is_closed());

    cache.purge_position(position_id, false).unwrap();

    // Since this was the only position, the account key should be removed entirely
    assert!(!cache.index.account_positions.contains_key(&account_id));

    let positions_for_account = cache.positions(None, None, None, Some(&account_id), None);
    assert!(positions_for_account.is_empty());
}

#[rstest]
fn test_update_own_order_book_with_market_order_does_not_panic(mut cache: Cache) {
    let audusd_sim = audusd_sim();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    // Create a LIMIT order to establish an own book for the instrument
    let limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();

    cache
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();
    cache.update_own_order_book(&limit_order);
    assert!(cache.own_order_book(&audusd_sim.id()).is_some());

    // Create a MARKET order (no price) and transition it to FILLED
    let market_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(50_000))
        .client_order_id(ClientOrderId::new("O-19700101-000000-001-001-2"))
        .build();

    cache
        .add_order(market_order.clone(), None, None, false)
        .unwrap();

    let submitted = TestOrderEventStubs::submitted(&market_order, AccountId::new("SIM-001"));
    let mut market_order_mut = market_order;
    market_order_mut.apply(submitted).unwrap();

    let accepted = TestOrderEventStubs::accepted(
        &market_order_mut,
        AccountId::new("SIM-001"),
        VenueOrderId::new("V-001"),
    );
    market_order_mut.apply(accepted).unwrap();

    let filled = TestOrderEventStubs::filled(
        &market_order_mut,
        &InstrumentAny::CurrencyPair(audusd_sim.clone()),
        Some(TradeId::new("T-001")),
        None,
        Some(Price::from("1.00010")),
        None,
        None,
        None,
        None,
        None,
    );
    market_order_mut.apply(filled).unwrap();

    // Should not panic - previously would panic at `.expect("OwnBookOrder must have a price")`
    cache.update_own_order_book(&market_order_mut);

    assert!(cache.own_order_book(&audusd_sim.id()).is_some());
}

#[rstest]
fn test_purge_closed_orders_also_purges_order_lists() {
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);

    let order_list_id = OrderListId::new("OL-001");

    let mut order1 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-001"))
        .order_list_id(order_list_id)
        .build();

    let mut order2 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-002"))
        .order_list_id(order_list_id)
        .build();

    let order_list = OrderList::new(
        order_list_id,
        instrument.id(),
        order1.strategy_id(),
        vec![order1.client_order_id(), order2.client_order_id()],
        UnixNanos::default(),
    );

    let account_id = AccountId::new("SIM-001");

    cache.add_order(order1.clone(), None, None, false).unwrap();
    cache.add_order(order2.clone(), None, None, false).unwrap();
    cache.add_order_list(order_list).unwrap();

    assert!(cache.order_list_exists(&order_list_id));

    // Transition order1: Initialized -> Submitted -> Accepted -> Filled
    let submitted1 = TestOrderEventStubs::submitted(&order1, account_id);
    update_order_with_event(&mut cache, &mut order1, submitted1);

    let accepted1 = TestOrderEventStubs::accepted(&order1, account_id, VenueOrderId::new("V-001"));
    update_order_with_event(&mut cache, &mut order1, accepted1);

    let filled1 = TestOrderEventStubs::filled(
        &order1,
        &instrument,
        Some(TradeId::new("T-1")),
        None,
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order1, filled1);

    // Transition order2: Initialized -> Submitted -> Accepted -> Canceled
    let submitted2 = TestOrderEventStubs::submitted(&order2, account_id);
    update_order_with_event(&mut cache, &mut order2, submitted2);

    let accepted2 = TestOrderEventStubs::accepted(&order2, account_id, VenueOrderId::new("V-002"));
    update_order_with_event(&mut cache, &mut order2, accepted2);

    let canceled2 =
        TestOrderEventStubs::canceled(&order2, account_id, Some(VenueOrderId::new("V-002")));
    update_order_with_event(&mut cache, &mut order2, canceled2);

    assert!(order1.is_closed());
    assert!(order2.is_closed());

    let ts_now = UnixNanos::from(1_000_000_000_000);
    cache.purge_closed_orders(ts_now, 0, false).unwrap();

    assert!(!cache.order_exists(&order1.client_order_id()));
    assert!(!cache.order_exists(&order2.client_order_id()));
    assert!(!cache.order_list_exists(&order_list_id));
}

#[rstest]
#[case::targeted(false)]
#[case::bulk(true)]
fn test_purge_order_removes_order_list_after_last_member(
    audusd_sim: CurrencyPair,
    #[case] bulk: bool,
) {
    let mut cache = Cache::default();
    let order_list_id = OrderListId::new("OL-001");
    let first_id = ClientOrderId::new("O-001");
    let second_id = ClientOrderId::new("O-002");
    let account_id = AccountId::new("SIM-001");

    for client_order_id in [first_id, second_id] {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(audusd_sim.id())
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .price(Price::from("1.00000"))
            .quantity(Quantity::from(100_000))
            .submit(true)
            .build();

        if client_order_id == first_id {
            order.set_order_list_id(order_list_id);
        }

        let venue_order_id = VenueOrderId::new(format!("V-{client_order_id}"));
        let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
        cache.add_order(order, None, None, false).unwrap();
        cache.update_order(&accepted).unwrap();
    }

    let strategy_id = cache.order_ref(&first_id).unwrap().strategy_id();

    let order_list = OrderList::new(
        order_list_id,
        audusd_sim.id(),
        strategy_id,
        vec![first_id, second_id],
        UnixNanos::default(),
    );

    cache.add_order_list(order_list.clone()).unwrap();

    cache.purge_order(first_id, false).unwrap();

    assert_eq!(
        cache.order_ref(&first_id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert_eq!(cache.order_list(&order_list_id), Some(&order_list));

    for client_order_id in [first_id, second_id] {
        let canceled = {
            let order = cache.order_ref(&client_order_id).unwrap();
            TestOrderEventStubs::canceled(&order, account_id, order.venue_order_id())
        };

        cache.update_order(&canceled).unwrap();
    }

    cache.purge_order(first_id, false).unwrap();

    assert!(!cache.order_exists(&first_id));
    assert_eq!(
        cache.order_ref(&second_id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert_eq!(cache.order_list(&order_list_id), Some(&order_list));

    if bulk {
        cache
            .purge_closed_orders(UnixNanos::from(u64::MAX), 0, false)
            .unwrap();
    } else {
        cache.purge_order(second_id, false).unwrap();
    }

    assert!(!cache.order_exists(&second_id));
    assert_eq!(cache.order_list(&order_list_id), None);
}

#[rstest]
fn test_purge_closed_orders_does_not_purge_order_list_with_open_orders() {
    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);

    let order_list_id = OrderListId::new("OL-001");

    let mut order1 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-001"))
        .order_list_id(order_list_id)
        .build();

    let mut order2 = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .client_order_id(ClientOrderId::new("O-002"))
        .order_list_id(order_list_id)
        .build();

    let order_list = OrderList::new(
        order_list_id,
        instrument.id(),
        order1.strategy_id(),
        vec![order1.client_order_id(), order2.client_order_id()],
        UnixNanos::default(),
    );

    let account_id = AccountId::new("SIM-001");

    cache.add_order(order1.clone(), None, None, false).unwrap();
    cache.add_order(order2.clone(), None, None, false).unwrap();
    cache.add_order_list(order_list).unwrap();

    // Close order1, leave order2 open
    let submitted1 = TestOrderEventStubs::submitted(&order1, account_id);
    update_order_with_event(&mut cache, &mut order1, submitted1);

    let accepted1 = TestOrderEventStubs::accepted(&order1, account_id, VenueOrderId::new("V-001"));
    update_order_with_event(&mut cache, &mut order1, accepted1);

    let filled1 = TestOrderEventStubs::filled(
        &order1,
        &instrument,
        Some(TradeId::new("T-1")),
        None,
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order1, filled1);

    let submitted2 = TestOrderEventStubs::submitted(&order2, account_id);
    update_order_with_event(&mut cache, &mut order2, submitted2);

    let accepted2 = TestOrderEventStubs::accepted(&order2, account_id, VenueOrderId::new("V-002"));
    update_order_with_event(&mut cache, &mut order2, accepted2);

    assert!(order1.is_closed());
    assert!(order2.is_open());

    let ts_now = UnixNanos::from(1_000_000_000_000);
    cache.purge_closed_orders(ts_now, 0, false).unwrap();

    // Order1 purged; order2 and list remain (order2 still in cache)
    assert!(!cache.order_exists(&order1.client_order_id()));
    assert!(cache.order_exists(&order2.client_order_id()));
    assert!(cache.order_list_exists(&order_list_id));
}

#[rstest]
fn test_purge_closed_orders_retains_closed_order_for_overflowing_buffer(audusd_sim: CurrencyPair) {
    let mut cache = Cache::default();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let order = closed_order_in_cache(&mut cache, &audusd_sim, "O-OVERFLOW-BUFFER");
    let client_order_id = order.client_order_id();
    assert!(cache.is_order_closed(&client_order_id));

    cache
        .purge_closed_orders(UnixNanos::from(u64::MAX), u64::MAX, false)
        .unwrap();

    assert!(
        cache.order(&client_order_id).is_some(),
        "an unrepresentable buffer must retain, not purge",
    );

    // Purgeable under a representable buffer, so the retention above is the overflow handling.
    cache
        .purge_closed_orders(UnixNanos::from(u64::MAX), 0, false)
        .unwrap();
    assert!(cache.order(&client_order_id).is_none());
}

#[rstest]
fn test_purge_closed_positions_retains_closed_position_for_overflowing_buffer(
    audusd_sim: CurrencyPair,
) {
    let mut cache = Cache::default();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let position_id = closed_position_in_cache(&mut cache, &audusd_sim, "P-OVERFLOW-BUFFER");
    assert!(cache.is_position_closed(&position_id));

    cache
        .purge_closed_positions(UnixNanos::from(u64::MAX), u64::MAX, false)
        .unwrap();

    assert!(
        cache.position_exists(&position_id),
        "an unrepresentable buffer must retain, not purge",
    );

    cache
        .purge_closed_positions(UnixNanos::from(u64::MAX), 0, false)
        .unwrap();
    assert!(!cache.position_exists(&position_id));
}

#[rstest]
fn test_purge_closed_positions_retains_position_closed_near_u64_max(audusd_sim: CurrencyPair) {
    let mut cache = Cache::default();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);
    let position_id = closed_position_in_cache(&mut cache, &audusd_sim, "P-NEAR-MAX");
    let mut position = cache.position(&position_id).unwrap().clone();
    position.ts_closed = Some(UnixNanos::from(u64::MAX - 1));
    cache.update_position(&position).unwrap();

    cache
        .purge_closed_positions(UnixNanos::from(u64::MAX), 60, false)
        .unwrap();

    assert!(cache.position_exists(&position_id));
}

#[rstest]
fn test_force_remove_from_own_order_book(mut cache: Cache) {
    let audusd_sim = audusd_sim();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    let limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();

    cache
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();
    cache.update_own_order_book(&limit_order);

    let submitted = TestOrderEventStubs::submitted(&limit_order, AccountId::new("SIM-001"));
    let mut limit_order_mut = limit_order;
    update_order_with_event(&mut cache, &mut limit_order_mut, submitted);

    assert!(cache.order_exists(&limit_order_mut.client_order_id()));
    assert!(
        cache
            .index
            .orders_inflight
            .contains(&limit_order_mut.client_order_id())
    );
    assert!(cache.own_order_book(&audusd_sim.id()).is_some());

    cache.force_remove_from_own_order_book(&limit_order_mut.client_order_id());

    assert!(
        !cache
            .index
            .orders_open
            .contains(&limit_order_mut.client_order_id())
    );
    assert!(
        !cache
            .index
            .orders_inflight
            .contains(&limit_order_mut.client_order_id())
    );
    assert!(
        !cache
            .index
            .orders_emulated
            .contains(&limit_order_mut.client_order_id())
    );
    assert!(
        !cache
            .index
            .orders_pending_cancel
            .contains(&limit_order_mut.client_order_id())
    );
    assert!(
        cache
            .index
            .orders_closed
            .contains(&limit_order_mut.client_order_id())
    );
}

#[rstest]
fn test_audit_own_order_books_retains_initialized_and_inflight_orders(mut cache: Cache) {
    let audusd_sim = audusd_sim();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    let limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    let client_order_id = limit_order.client_order_id();

    cache
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();
    cache.update_own_order_book(&limit_order);

    assert!(cache.is_order_active_local(&client_order_id));

    cache.audit_own_order_books();

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    assert!(own_book.is_order_in_book(&client_order_id));

    let submitted = TestOrderEventStubs::submitted(&limit_order, AccountId::new("SIM-001"));
    let mut limit_order_mut = limit_order;
    update_order_with_event(&mut cache, &mut limit_order_mut, submitted);

    cache.audit_own_order_books();

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    assert!(own_book.is_order_in_book(&client_order_id));
    assert_eq!(own_book.bids().count(), 1);
}

#[rstest]
#[case::emulated(false, OrderStatus::Emulated)]
#[case::released(true, OrderStatus::Released)]
fn test_audit_own_order_books_retains_emulated_and_released_orders(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
    #[case] release: bool,
    #[case] expected_status: OrderStatus,
) {
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .emulation_trigger(TriggerType::LastPrice)
        .build();
    let client_order_id = order.client_order_id();

    cache.add_order(order.clone(), None, None, false).unwrap();

    let emulated = build_order_emulated(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
    );
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Emulated(emulated));

    if release {
        let released = build_order_released(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            client_order_id,
            Price::from("1.00000"),
        );
        update_order_with_event(&mut cache, &mut order, OrderEventAny::Released(released));
    }

    cache.update_own_order_book(&order);

    assert_eq!(order.status(), expected_status);
    assert!(cache.is_order_active_local(&client_order_id));

    cache.audit_own_order_books();

    let own_book = cache.own_order_book(&audusd_sim.id).unwrap();
    assert!(own_book.is_order_in_book(&client_order_id));
    assert_eq!(own_book.bids().count(), 1);
}

#[rstest]
fn test_audit_own_order_books_removes_closed(mut cache: Cache) {
    let audusd_sim = audusd_sim();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    let limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();

    cache
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();
    cache.update_own_order_book(&limit_order);

    let submitted = TestOrderEventStubs::submitted(&limit_order, AccountId::new("SIM-001"));
    let mut limit_order_mut = limit_order;
    update_order_with_event(&mut cache, &mut limit_order_mut, submitted);

    let accepted = TestOrderEventStubs::accepted(
        &limit_order_mut,
        AccountId::new("SIM-001"),
        VenueOrderId::new("V-001"),
    );
    update_order_with_event(&mut cache, &mut limit_order_mut, accepted);

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    assert!(own_book.is_order_in_book(&limit_order_mut.client_order_id()));
    assert_eq!(own_book.bids().count(), 1);

    let canceled = TestOrderEventStubs::canceled(
        &limit_order_mut,
        AccountId::new("SIM-001"),
        Some(VenueOrderId::new("V-001")),
    );
    update_order_with_event(&mut cache, &mut limit_order_mut, canceled);

    cache
        .own_order_book_mut(&audusd_sim.id())
        .unwrap()
        .add(limit_order_mut.to_own_book_order());

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    assert!(
        own_book.is_order_in_book(&limit_order_mut.client_order_id()),
        "test setup must leave a stale closed order in the own book"
    );

    cache.audit_own_order_books();

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    assert!(!own_book.is_order_in_book(&limit_order_mut.client_order_id()));
    assert_eq!(own_book.bids().count(), 0);
}

#[rstest]
fn test_update_order_removes_closed_ioc_from_existing_own_book(mut cache: Cache) {
    let audusd_sim = audusd_sim();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    let limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .time_in_force(TimeInForce::Ioc)
        .build();

    cache
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();
    cache.update_own_order_book(&limit_order);

    let mut live_order = limit_order;
    let submitted = TestOrderEventStubs::submitted(&live_order, AccountId::new("SIM-001"));
    update_order_with_event(&mut cache, &mut live_order, submitted);

    let accepted = TestOrderEventStubs::accepted(
        &live_order,
        AccountId::new("SIM-001"),
        VenueOrderId::new("V-IOC"),
    );
    update_order_with_event(&mut cache, &mut live_order, accepted);

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    assert_eq!(
        own_book.bid_client_order_ids(),
        vec![live_order.client_order_id()]
    );
    assert_eq!(
        own_book.bid_quantity(None, None, None, None, None),
        IndexMap::from([(dec!(1.00000), dec!(100_000))])
    );

    let canceled = TestOrderEventStubs::canceled(
        &live_order,
        AccountId::new("SIM-001"),
        Some(VenueOrderId::new("V-IOC")),
    );
    update_order_with_event(&mut cache, &mut live_order, canceled);

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    assert!(own_book.bid_client_order_ids().is_empty());
    assert_eq!(own_book.bids().count(), 0);
}

#[rstest]
#[case::ioc(TimeInForce::Ioc)]
#[case::fok(TimeInForce::Fok)]
fn test_update_order_keeps_immediate_order_out_of_existing_own_book(
    mut cache: Cache,
    #[case] time_in_force: TimeInForce,
) {
    let audusd_sim = audusd_sim();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();
    cache
        .add_own_order_book(OwnOrderBook::new(audusd_sim.id()))
        .unwrap();

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .time_in_force(time_in_force)
        .build();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, AccountId::new("SIM-001"));
    update_order_with_event(&mut cache, &mut order, submitted);
    let accepted = TestOrderEventStubs::accepted(
        &order,
        AccountId::new("SIM-001"),
        VenueOrderId::new("V-IMMEDIATE"),
    );
    update_order_with_event(&mut cache, &mut order, accepted);

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    assert_eq!(order.status(), OrderStatus::Accepted);
    assert!(own_book.bid_client_order_ids().is_empty());
    assert_eq!(own_book.update_count, 0);
}

#[rstest]
fn test_update_order_adds_emulated_order_to_existing_own_book_on_release(mut cache: Cache) {
    let audusd_sim = audusd_sim();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();
    cache
        .add_own_order_book(OwnOrderBook::new(audusd_sim.id()))
        .unwrap();

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let emulated = build_order_emulated(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
    );
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Emulated(emulated));
    let emulated_ids = cache
        .own_order_book(&audusd_sim.id())
        .unwrap()
        .bid_client_order_ids();

    let released = build_order_released(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        Price::from("1.00000"),
    );
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Released(released));

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    let own_order = own_book.bids().next().unwrap().orders[&client_order_id];
    assert!(emulated_ids.is_empty());
    assert_eq!(order.status(), OrderStatus::Released);
    assert_eq!(own_book.bid_client_order_ids(), vec![client_order_id]);
    assert_eq!(own_order.status, OrderStatus::Released);
    assert_eq!(own_order.price, Price::from("1.00000"));
    assert_eq!(own_order.size, Quantity::from(100_000));
}

#[rstest]
fn test_update_order_adds_quote_quantity_order_to_existing_own_book_after_conversion(
    mut cache: Cache,
) {
    let audusd_sim = audusd_sim();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();
    cache
        .add_own_order_book(OwnOrderBook::new(audusd_sim.id()))
        .unwrap();

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("0.80000"))
        .quote_quantity(true)
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();

    let submitted = TestOrderEventStubs::submitted(&order, AccountId::new("SIM-001"));
    update_order_with_event(&mut cache, &mut order, submitted);
    let accepted = TestOrderEventStubs::accepted(
        &order,
        AccountId::new("SIM-001"),
        VenueOrderId::new("V-QUOTE"),
    );
    update_order_with_event(&mut cache, &mut order, accepted);
    let accepted_ids = cache
        .own_order_book(&audusd_sim.id())
        .unwrap()
        .bid_client_order_ids();

    let converted = build_order_updated(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        Quantity::from(125_000),
        order.venue_order_id(),
        order.account_id(),
        order.price(),
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Updated(converted));

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    let own_order = own_book.bids().next().unwrap().orders[&client_order_id];
    assert!(accepted_ids.is_empty());
    assert!(!order.is_quote_quantity());
    assert_eq!(own_book.bid_client_order_ids(), vec![client_order_id]);
    assert_eq!(own_order.status, OrderStatus::Accepted);
    assert_eq!(own_order.price, Price::from("0.80000"));
    assert_eq!(own_order.size, Quantity::from(125_000));
}

#[rstest]
fn test_update_order_applies_fill_with_stale_unowned_venue_id(mut cache: Cache) {
    let audusd_sim = audusd_sim();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    let limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();

    cache
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();
    cache.update_own_order_book(&limit_order);

    let mut live_order = limit_order;
    let submitted = TestOrderEventStubs::submitted(&live_order, AccountId::new("SIM-001"));
    update_order_with_event(&mut cache, &mut live_order, submitted);

    let accepted = TestOrderEventStubs::accepted(
        &live_order,
        AccountId::new("SIM-001"),
        VenueOrderId::new("V-ORIGINAL"),
    );
    update_order_with_event(&mut cache, &mut live_order, accepted);

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    assert!(own_book.bids().count() > 0);
    assert!(
        cache
            .index
            .orders_open
            .contains(&live_order.client_order_id())
    );

    let filled = build_order_filled(
        live_order.trader_id(),
        live_order.strategy_id(),
        audusd_sim.id(),
        live_order.client_order_id(),
        VenueOrderId::new("V-CONFLICT"),
        AccountId::new("SIM-001"),
        TradeId::new("T-CONFLICT"),
        live_order.order_side(),
        live_order.order_type(),
        live_order.quantity(),
        Price::from("1.00000"),
        audusd_sim.quote_currency(),
        LiquiditySide::Maker,
        Some(PositionId::new("P-CONFLICT")),
        Some(Money::from("0 USD")),
    );
    let updated = cache.update_order(&OrderEventAny::Filled(filled)).unwrap();

    let own_book = cache.own_order_book(&audusd_sim.id()).unwrap();
    assert!(updated.is_closed());
    assert!(live_order.is_open());
    assert_eq!(own_book.bids().count(), 0);
    assert!(
        !cache
            .index
            .orders_open
            .contains(&live_order.client_order_id())
    );
    assert!(
        cache
            .index
            .orders_closed
            .contains(&live_order.client_order_id())
    );
    assert_eq!(
        cache
            .order(&live_order.client_order_id())
            .unwrap()
            .venue_order_id(),
        Some(VenueOrderId::new("V-CONFLICT"))
    );
    assert_eq!(
        cache.venue_order_id(&live_order.client_order_id()),
        Some(&VenueOrderId::new("V-ORIGINAL"))
    );
    assert_eq!(
        cache.client_order_id(&VenueOrderId::new("V-CONFLICT")),
        None
    );
}

#[rstest]
fn test_update_order_rejects_fill_with_venue_id_owned_by_another_order_atomically(
    mut cache: Cache,
) {
    let audusd_sim = audusd_sim();
    let owner_id = ClientOrderId::new("O-OWNER");
    let owned_venue_order_id = VenueOrderId::new("V-OWNED");
    cache
        .add_venue_order_id(&owner_id, &owned_venue_order_id, false)
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .client_order_id(ClientOrderId::new("O-CLAIMANT"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();
    cache.add_order(order.clone(), None, None, false).unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, AccountId::new("SIM-001"));
    let submitted_order = cache.update_order(&submitted).unwrap();
    let accepted = TestOrderEventStubs::accepted(
        &submitted_order,
        AccountId::new("SIM-001"),
        VenueOrderId::new("V-ACCEPTED"),
    );
    let accepted_order = cache.update_order(&accepted).unwrap();
    let canonical_before = cache
        .order(&accepted_order.client_order_id())
        .unwrap()
        .clone();
    let filled = build_order_filled(
        accepted_order.trader_id(),
        accepted_order.strategy_id(),
        audusd_sim.id(),
        accepted_order.client_order_id(),
        owned_venue_order_id,
        AccountId::new("SIM-001"),
        TradeId::new("T-CONFLICT"),
        accepted_order.order_side(),
        accepted_order.order_type(),
        accepted_order.quantity(),
        Price::from("1.00000"),
        audusd_sim.quote_currency(),
        LiquiditySide::Maker,
        Some(PositionId::new("P-CONFLICT")),
        Some(Money::from("0 USD")),
    );

    let error = cache
        .update_order(&OrderEventAny::Filled(filled))
        .unwrap_err();

    assert!(error.is::<VenueOrderIdOwnershipError>());
    assert_eq!(
        cache
            .order(&accepted_order.client_order_id())
            .unwrap()
            .clone(),
        canonical_before
    );
    assert_eq!(
        cache.venue_order_id(&accepted_order.client_order_id()),
        Some(&VenueOrderId::new("V-ACCEPTED"))
    );
    assert_eq!(
        cache.client_order_id(&owned_venue_order_id),
        Some(&owner_id)
    );
}

#[rstest]
fn test_update_order_allows_venue_id_change_for_order_updated(mut cache: Cache) {
    let audusd_sim = audusd_sim();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    let limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();

    cache
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();

    let mut live_order = limit_order;
    let submitted = TestOrderEventStubs::submitted(&live_order, AccountId::new("SIM-001"));
    update_order_with_event(&mut cache, &mut live_order, submitted);

    let original_venue_order_id = VenueOrderId::new("V-ORIGINAL");
    let accepted = TestOrderEventStubs::accepted(
        &live_order,
        AccountId::new("SIM-001"),
        original_venue_order_id,
    );
    update_order_with_event(&mut cache, &mut live_order, accepted);

    let new_venue_order_id = VenueOrderId::new("V-UPDATED");
    let updated = OrderEventAny::Updated(build_order_updated(
        live_order.trader_id(),
        live_order.strategy_id(),
        audusd_sim.id(),
        live_order.client_order_id(),
        live_order.quantity(),
        Some(new_venue_order_id),
        Some(AccountId::new("SIM-001")),
        live_order.price(),
        None,
        None,
    ));
    update_order_with_event(&mut cache, &mut live_order, updated);

    assert_eq!(live_order.venue_order_id(), Some(new_venue_order_id));
    assert_eq!(
        cache.venue_order_id(&live_order.client_order_id()),
        Some(&new_venue_order_id)
    );
    assert_eq!(
        cache.client_order_id(&new_venue_order_id),
        Some(&live_order.client_order_id())
    );
    assert_eq!(
        cache.client_order_id(&original_venue_order_id),
        Some(&live_order.client_order_id())
    );
}

#[rstest]
fn test_update_own_order_book_does_not_create_book_for_closed_order(mut cache: Cache) {
    let audusd_sim = audusd_sim();
    cache
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()))
        .unwrap();

    let limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();

    cache
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();

    let mut live_order = limit_order;
    let submitted = TestOrderEventStubs::submitted(&live_order, AccountId::new("SIM-001"));
    update_order_with_event(&mut cache, &mut live_order, submitted);

    let accepted = TestOrderEventStubs::accepted(
        &live_order,
        AccountId::new("SIM-001"),
        VenueOrderId::new("V-CLOSED"),
    );
    update_order_with_event(&mut cache, &mut live_order, accepted);

    let canceled = TestOrderEventStubs::canceled(
        &live_order,
        AccountId::new("SIM-001"),
        Some(VenueOrderId::new("V-CLOSED")),
    );
    update_order_with_event(&mut cache, &mut live_order, canceled);

    assert!(cache.own_order_book(&audusd_sim.id()).is_none());

    cache.update_own_order_book(&live_order);

    assert!(cache.own_order_book(&audusd_sim.id()).is_none());
}

#[rstest]
fn test_own_order_book_lifecycle_sequence(mut cache: Cache) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    cache.add_instrument(instrument.clone()).unwrap();

    let limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();

    cache
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();
    cache.update_own_order_book(&limit_order);

    let mut live_order = limit_order;

    let submitted = TestOrderEventStubs::submitted(&live_order, AccountId::new("SIM-001"));
    update_order_with_event(&mut cache, &mut live_order, submitted);

    let venue_order_id = VenueOrderId::new("V-LCYCLE");
    let accepted =
        TestOrderEventStubs::accepted(&live_order, AccountId::new("SIM-001"), venue_order_id);
    update_order_with_event(&mut cache, &mut live_order, accepted);

    let own_book = cache.own_order_book(&instrument.id()).unwrap();
    assert!(own_book.bids().count() > 0);

    let partial_fill = TestOrderEventStubs::filled(
        &live_order,
        &instrument,
        None,
        None,
        None,
        Some(Quantity::from(50_000)),
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut live_order, partial_fill);

    let own_book = cache.own_order_book(&instrument.id()).unwrap();
    assert!(own_book.bids().count() > 0);

    let canceled = TestOrderEventStubs::canceled(
        &live_order,
        AccountId::new("SIM-001"),
        Some(VenueOrderId::new("V-LCYCLE")),
    );
    update_order_with_event(&mut cache, &mut live_order, canceled);
    cache.update_own_order_book(&live_order);

    let own_book = cache.own_order_book(&instrument.id()).unwrap();
    assert_eq!(own_book.bids().count(), 0);
}

#[rstest]
fn test_own_order_book_pending_cancel_persists_until_final(mut cache: Cache) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    cache.add_instrument(instrument.clone()).unwrap();

    let limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();

    cache
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();
    cache.update_own_order_book(&limit_order);

    let mut live_order = limit_order;
    let accepted = TestOrderEventStubs::accepted(
        &live_order,
        AccountId::new("SIM-001"),
        VenueOrderId::new("V-PENDING"),
    );
    update_order_with_event(&mut cache, &mut live_order, accepted);

    cache.update_order_pending_cancel_local(&live_order);
    cache.audit_own_order_books();

    let own_book = cache.own_order_book(&instrument.id()).unwrap();
    assert!(own_book.bids().count() > 0);

    let canceled = TestOrderEventStubs::canceled(
        &live_order,
        AccountId::new("SIM-001"),
        Some(VenueOrderId::new("V-PENDING")),
    );
    update_order_with_event(&mut cache, &mut live_order, canceled);
    cache.update_own_order_book(&live_order);

    let own_book = cache.own_order_book(&instrument.id()).unwrap();
    assert_eq!(own_book.bids().count(), 0);
}

#[rstest]
fn test_update_own_order_book_reinserts_missing_levels(mut cache: Cache) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    cache.add_instrument(instrument.clone()).unwrap();

    let limit_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();

    cache
        .add_order(limit_order.clone(), None, None, false)
        .unwrap();
    cache.update_own_order_book(&limit_order);

    let mut live_order = limit_order;
    let accepted = TestOrderEventStubs::accepted(
        &live_order,
        AccountId::new("SIM-001"),
        VenueOrderId::new("V-REINSERT"),
    );
    update_order_with_event(&mut cache, &mut live_order, accepted);

    {
        let own_book = cache
            .own_books
            .get_mut(&instrument.id())
            .expect("own book missing");
        own_book.clear();
    }

    cache.update_own_order_book(&live_order);

    let own_book = cache.own_order_book(&instrument.id()).unwrap();
    let bids = own_book.bids_as_map(None, None, None);
    let reinserted = &bids[&dec!(1.00000)];
    assert_eq!(bids.len(), 1);
    assert_eq!(reinserted.len(), 1);
    assert_eq!(reinserted[0].client_order_id, live_order.client_order_id());
    assert_eq!(
        reinserted[0].venue_order_id,
        Some(VenueOrderId::new("V-REINSERT"))
    );
    assert_eq!(reinserted[0].price, Price::from("1.00000"));
    assert_eq!(reinserted[0].size, Quantity::from(100_000));
    assert_eq!(reinserted[0].status, OrderStatus::Accepted);
    assert_eq!(
        own_book.bid_client_order_ids(),
        vec![live_order.client_order_id()]
    );
}

#[rstest]
#[case::indexed(Cache::add_position, false)]
#[case::orderless(Cache::add_position_without_order, false)]
#[case::replacement(
    |cache: &mut Cache, position: &Position, oms_type: OmsType| {
        cache.replace_position(position, oms_type, true, false)
    },
    true
)]
fn test_closed_position_insertion_indexes_and_purges(
    #[case] insert: fn(&mut Cache, &Position, OmsType) -> anyhow::Result<()>,
    #[case] replace_open: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let mut source = Cache::default();
    let position_id = closed_position_in_cache(&mut source, &instrument, "P-CLOSED-INSERT");
    let closed = source.position(&position_id).unwrap().clone();
    let mut cache = Cache::default();

    if replace_open {
        let opened = Position::new(&instrument, closed.events[0].clone());
        cache.add_position(&opened, OmsType::Netting).unwrap();
    }

    insert(&mut cache, &closed, OmsType::Netting).unwrap();

    let state = (
        cache.position(&position_id).unwrap().is_closed(),
        cache.is_position_open(&position_id),
        cache.is_position_closed(&position_id),
    );

    let open_ids = cache.position_open_ids(None, None, None, None);
    let closed_ids = cache.position_closed_ids(None, None, None, None);

    cache
        .purge_closed_positions(UnixNanos::from(3_000_000_000), 0, false)
        .unwrap();

    assert_eq!(state, (true, false, true));
    assert!(open_ids.is_empty());
    assert_eq!(closed_ids, AHashSet::from([position_id]));
    assert!(!cache.position_exists(&position_id));
}

#[rstest]
fn test_replace_position_moves_netting_account_index(mut cache: Cache, audusd_sim: CurrencyPair) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let netting_id = format!("{}-{}", instrument.id(), StrategyId::test_default());
    let position_id = closed_position_in_cache(&mut cache, &instrument, &netting_id);
    let old_account_id = cache.position(&position_id).unwrap().account_id;
    let new_account_id = AccountId::new("SIM-REOPEN");
    let other_position = snapshot_test_position();
    cache
        .add_position_without_order(&other_position, OmsType::Hedging)
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::new("O-REOPEN"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = OrderFilledTestBuilder::new(&order, &instrument)
        .position_id(position_id)
        .account_id(new_account_id)
        .trade_id(TradeId::new("T-REOPEN"))
        .ts_event(UnixNanos::from(3_000_000_000))
        .build();

    let OrderEventAny::Filled(fill) = fill else {
        panic!("Expected the reopen fill");
    };

    let reopened = Position::new(&instrument, fill);
    cache
        .replace_position(&reopened, OmsType::Netting, true, false)
        .unwrap();

    let assert_indexes = |cache: &Cache| {
        assert_eq!(
            cache.position(&position_id).unwrap().account_id,
            new_account_id
        );
        assert_eq!(cache.oms_type(&position_id), Some(OmsType::Netting));
        assert_eq!(
            cache.position_ids(None, None, None, Some(&old_account_id)),
            AHashSet::from([other_position.id]),
        );
        assert_eq!(
            cache.position_open_ids(None, None, None, Some(&old_account_id)),
            AHashSet::from([other_position.id]),
        );
        assert_eq!(
            cache.position_ids(None, None, None, Some(&new_account_id)),
            AHashSet::from([position_id]),
        );
        assert_eq!(
            cache.position_open_ids(None, None, None, Some(&new_account_id)),
            AHashSet::from([position_id]),
        );
        assert!(cache.position_closed_ids(None, None, None, None).is_empty());
    };

    assert_indexes(&cache);
    cache.build_index();
    assert_indexes(&cache);
}

#[rstest]
fn test_position_flip_netting_mode_cleans_up_closed_index() {
    // Regression test for NETTING position flip index corruption (issue #3081)
    // Verifies that when a position ID is reused in NETTING mode,
    // add_position removes the position from the closed index

    let mut cache = Cache::default();
    let audusd_sim = audusd_sim();
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim);

    // Create initial buy order to open LONG position
    let order1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    // Fill the buy order to open LONG position
    let fill1 = TestOrderEventStubs::filled(
        &order1,
        &audusd_sim,
        Some(TradeId::new("T-1")),            // trade_id
        Some(PositionId::new("P-1")),         // position_id
        Some(Price::from("1.00000")),         // last_px
        None,                                 // last_qty
        None,                                 // liquidity_side
        None,                                 // commission
        Some(UnixNanos::from(1_000_000_000)), // ts_filled_ns
        None,                                 // account_id
    );

    let mut position = Position::new(&audusd_sim, fill1.into());
    let position_id = position.id;

    // Add position to cache
    cache.add_position(&position, OmsType::Netting).unwrap();

    // Verify position is LONG and in open index
    assert!(position.is_long());
    assert!(!position.is_closed());
    assert!(cache.is_position_open(&position_id));
    assert!(!cache.is_position_closed(&position_id));

    // Create a SELL order that closes the position (makes it FLAT)
    let order2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();

    // Fill the sell order to close position to FLAT
    let fill2 = TestOrderEventStubs::filled(
        &order2,
        &audusd_sim,
        Some(TradeId::new("T-2")),            // trade_id
        Some(position_id),                    // position_id (same ID in NETTING)
        Some(Price::from("1.00010")),         // last_px
        None,                                 // last_qty
        None,                                 // liquidity_side
        None,                                 // commission
        Some(UnixNanos::from(2_000_000_000)), // ts_filled_ns
        None,                                 // account_id
    );

    position.apply(&fill2.into());
    cache.update_position(&position).unwrap();

    // Verify position is now FLAT (closed)
    assert_eq!(position.side, PositionSide::Flat);
    assert!(position.is_closed());
    assert!(cache.is_position_closed(&position_id));
    assert!(!cache.is_position_open(&position_id));

    // Snapshot the closed position before reusing the ID (as execution engine does)
    cache.snapshot_position(&position).unwrap();

    // Create a new BUY order to reopen the position (NETTING mode reuses the ID)
    let order3 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(50_000))
        .build();

    // Fill to create a new LONG position with the same position ID
    let fill3 = TestOrderEventStubs::filled(
        &order3,
        &audusd_sim,
        Some(TradeId::new("T-3")),            // trade_id
        Some(position_id),                    // position_id (reused in NETTING)
        Some(Price::from("1.00020")),         // last_px
        None,                                 // last_qty
        None,                                 // liquidity_side
        None,                                 // commission
        Some(UnixNanos::from(3_000_000_000)), // ts_filled_ns
        None,                                 // account_id
    );

    // Create new position object with the same ID (as execution engine does)
    let position_reopened = Position::new(&audusd_sim, fill3.into());
    assert_eq!(position_reopened.id, position_id); // Same ID reused

    // Add the reopened position to cache
    // THIS IS THE KEY TEST: add_position should remove from closed index
    cache
        .add_position(&position_reopened, OmsType::Netting)
        .unwrap();

    // The reopened position should be in open index, NOT closed index
    assert!(position_reopened.is_long());
    assert!(!position_reopened.is_closed());
    assert!(
        cache.is_position_open(&position_id),
        "Position should be in open index"
    );
    assert!(
        !cache.is_position_closed(&position_id),
        "Position should NOT be in closed index (bug fixed)"
    );

    // Verify position counts
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 1);
    assert_eq!(cache.positions_open_count(None, None, None, None, None), 1);
    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        0
    );

    // Verify the snapshot exists
    assert!(cache.position_snapshots.contains_key(&position_id));

    // Verify the active position is LONG with correct quantity
    let cached_pos = cache.position(&position_id).unwrap();
    assert_eq!(cached_pos.side, PositionSide::Long);
    assert_eq!(cached_pos.quantity, Quantity::from(50_000));
    assert_eq!(cached_pos.event_count(), 1); // Only the reopen fill event
}

#[rstest]
fn test_position_snapshots_round_trip(mut cache: Cache) {
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim());

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        Some(TradeId::new("T-1")),
        Some(PositionId::new("P-1")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        Some(UnixNanos::from(1_000_000_000)),
        None,
    );
    let position = Position::new(&audusd_sim, fill.into());
    let position_id = position.id;
    let account_id = position.account_id;

    let first_ref = cache.snapshot_position_encoded(&position).unwrap();
    cache.snapshot_position(&position).unwrap();
    cache.snapshot_position(&position).unwrap();

    // Frames are stored as one entry per call, not concatenated
    let frames = cache.position_snapshot_bytes(&position_id).unwrap();
    assert_eq!(frames.len(), 3);
    assert_eq!(
        first_ref.blob_ref,
        position_snapshot_blob_ref(&position_id, 0),
    );
    assert_eq!(first_ref.blob.as_ref(), frames[0].as_slice());
    assert_eq!(
        cache
            .load_snapshot_blob(&first_ref.blob_ref)
            .unwrap()
            .unwrap(),
        first_ref.blob,
    );

    // All snapshots round-trip via position_snapshots()
    let snapshots = cache.position_snapshots(Some(&position_id), None);
    assert_eq!(snapshots.len(), 3);

    // Each snapshot has a unique ID derived from the original (UUID suffix)
    let prefix = format!("{}-", position_id.as_str());

    for snapshot in &snapshots {
        assert!(snapshot.id.as_str().starts_with(&prefix));
        assert_ne!(snapshot.id, position_id);
    }

    let unique_ids: AHashSet<_> = snapshots.iter().map(|p| p.id).collect();
    assert_eq!(unique_ids.len(), 3);

    // Account filter keeps matching snapshots
    assert_eq!(cache.position_snapshots(None, Some(&account_id)).len(), 3,);
    // Account filter drops non-matching snapshots
    assert!(
        cache
            .position_snapshots(None, Some(&AccountId::new("OTHER-000")))
            .is_empty(),
    );
}

#[rstest]
fn test_position_snapshot_blobs_exclude_replay_state(mut cache: Cache) {
    let mut position = snapshot_test_position();
    let position_id = position.id;
    let fill = position.events[0].clone();

    cache.snapshot_position(&position).unwrap();

    // Grow the replay log as NETTING close/reopen cycles would
    for _ in 0..1000 {
        position
            .replay_events
            .push(PositionReplayEvent::Filled(fill.clone()));
    }

    cache.snapshot_position(&position).unwrap();

    // Blob size is independent of the replay-log length
    let frames = cache.position_snapshot_bytes(&position_id).unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].len(), frames[1].len());

    let snapshots = cache.position_snapshots(Some(&position_id), None);
    assert_eq!(snapshots.len(), 2);

    for snapshot in &snapshots {
        assert!(snapshot.replay_events.is_empty());
        assert!(snapshot.fill_voids.is_empty());
        assert_eq!(snapshot.realized_pnl, position.realized_pnl);
        assert_eq!(snapshot.account_id, position.account_id);
        assert_eq!(snapshot.quantity, position.quantity);
    }
}

fn snapshot_test_position() -> Position {
    let audusd_sim = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &audusd_sim,
        Some(TradeId::new("T-1")),
        Some(PositionId::new("P-1")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        Some(UnixNanos::from(1_000_000_000)),
        None,
    );
    Position::new(&audusd_sim, fill.into())
}

#[rstest]
fn test_database_purge_is_opt_in(
    #[values(false, true)] persist: bool,
    #[values(false, true)] bulk: bool,
) {
    let (database, calls) = SnapshotBlobTestDatabase::database_recorder();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = closed_order_in_cache(&mut cache, &instrument, "O-DATABASE-PURGE");
    let position_id = closed_position_in_cache(&mut cache, &instrument, "P-DATABASE-PURGE");
    let account_id = AccountId::from("SIM-DB-PURGE");
    let first = account_state_with_balances(account_id, &[Currency::USD()]);
    let mut second = first.clone();
    second.event_id = UUID4::new();
    second.ts_event = UnixNanos::from(10);
    second.ts_init = UnixNanos::from(11);
    let account = AccountAny::from_events(&[first.clone(), second.clone()]).unwrap();
    cache.add_account(account).unwrap();
    let position = cache.position(&position_id).unwrap().clone();
    let anchor = cache.snapshot_position_encoded(&position).unwrap();
    if bulk {
        cache
            .purge_closed_orders(UnixNanos::from(u64::MAX), 0, persist)
            .unwrap();
        cache
            .purge_closed_positions(UnixNanos::from(u64::MAX), 0, persist)
            .unwrap();
    } else {
        cache.purge_order(order.client_order_id(), persist).unwrap();
        cache.purge_position(position_id, persist).unwrap();
    }

    cache
        .purge_account_events(UnixNanos::from(u64::MAX), 0, persist)
        .unwrap();

    let calls = calls.lock();
    assert_eq!(
        calls.order_deletes,
        if persist {
            vec![order.client_order_id()]
        } else {
            vec![]
        }
    );
    assert_eq!(
        calls.position_deletes,
        if persist { vec![position_id] } else { vec![] }
    );
    assert_eq!(
        calls.account_event_deletes,
        if persist {
            vec![(account_id, first.event_id.to_string())]
        } else {
            vec![]
        }
    );
    assert!(!cache.order_exists(&order.client_order_id()));
    assert!(!cache.position_exists(&position_id));
    assert_eq!(cache.account(&account_id).unwrap().events(), vec![second]);
    assert_eq!(cache.get(&anchor.blob_ref).unwrap(), Some(&anchor.blob));
}

#[rstest]
fn test_database_purge_failure_does_not_block_memory_purge(#[values(false, true)] bulk: bool) {
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    database.fail_persistence_io = true;
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = closed_order_in_cache(&mut cache, &instrument, "O-FAILED-PURGE");
    let position_id = closed_position_in_cache(&mut cache, &instrument, "P-FAILED-PURGE");
    if bulk {
        cache.purge_closed_orders(UnixNanos::from(u64::MAX), 0, true)
    } else {
        cache.purge_order(order.client_order_id(), true)
    }
    .unwrap();

    if bulk {
        cache.purge_closed_positions(UnixNanos::from(u64::MAX), 0, true)
    } else {
        cache.purge_position(position_id, true)
    }
    .unwrap();

    assert!(!cache.order_exists(&order.client_order_id()));
    assert!(!cache.is_order_closed(&order.client_order_id()));
    assert_eq!(
        cache.client_order_id(&order.venue_order_id().unwrap()),
        None
    );
    assert!(!cache.is_position_closed(&position_id));
    assert!(!cache.position_exists(&position_id));
    assert_eq!(calls.lock().order_deletes, vec![order.client_order_id()]);
    assert_eq!(calls.lock().position_deletes, vec![position_id]);
}

#[rstest]
fn test_database_purge_skips_open_entities() {
    let (database, calls) = SnapshotBlobTestDatabase::database_recorder();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim().id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let accepted = TestOrderEventStubs::accepted(
        &order,
        AccountId::from("SIM-001"),
        VenueOrderId::from("V-OPEN"),
    );
    cache.add_order(order.clone(), None, None, false).unwrap();
    update_order_with_event(&mut cache, &mut order, accepted);
    let position = snapshot_test_position();
    cache
        .add_position_without_order(&position, OmsType::Hedging)
        .unwrap();

    cache.purge_order(order.client_order_id(), true).unwrap();
    cache.purge_position(position.id, true).unwrap();
    cache
        .purge_closed_orders(UnixNanos::from(u64::MAX), 0, true)
        .unwrap();
    cache
        .purge_closed_positions(UnixNanos::from(u64::MAX), 0, true)
        .unwrap();

    assert!(cache.order_exists(&order.client_order_id()));
    assert!(cache.position_exists(&position.id));
    assert!(calls.lock().order_deletes.is_empty());
    assert!(calls.lock().position_deletes.is_empty());
}

#[rstest]
fn test_database_explicit_state_operations(#[values(false, true)] fail: bool) {
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    database.fail_persistence_io = fail;
    let cache = Cache::new(None, Some(Box::new(database)));
    let actor_id = ActorId::from("ACTOR-DB");
    let strategy_id = StrategyId::from("STRATEGY-DB");
    let timestamp = UnixNanos::from(123_456_789);

    let results = [
        cache.delete_actor(&actor_id),
        cache.delete_strategy(&strategy_id),
        cache.heartbeat(timestamp),
    ];

    for result in results {
        result.unwrap();
    }

    let calls = calls.lock();
    assert_eq!(calls.actor_deletes, vec![actor_id]);
    assert_eq!(calls.strategy_deletes, vec![strategy_id]);
    assert_eq!(calls.heartbeats, vec![timestamp]);
}

#[rstest]
fn test_database_lazy_loads_cache_the_result() {
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    let mut pair = audusd_sim();
    pair.ts_event = UnixNanos::from(123);
    pair.ts_init = UnixNanos::from(456);
    let instrument = InstrumentAny::CurrencyPair(pair);
    let synthetic = SyntheticInstrument::default();
    database
        .instruments
        .insert(instrument.id(), instrument.clone());
    database.synthetics.insert(synthetic.id, synthetic.clone());
    let mut cache = Cache::new(None, Some(Box::new(database)));
    assert_eq!(cache.synthetics_revision(), 0);

    for _ in 0..2 {
        let loaded = cache.load_instrument(&instrument.id()).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(&instrument).unwrap()
        );
        let loaded = cache.load_synthetic(&synthetic.id).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(loaded).unwrap(),
            serde_json::to_value(&synthetic).unwrap()
        );
    }

    assert_eq!(cache.synthetics_revision(), 1);
    assert_eq!(calls.lock().instrument_loads, vec![instrument.id()]);
    assert_eq!(calls.lock().synthetic_loads, vec![synthetic.id]);
    assert!(cache.load_synthetic(&instrument.id()).is_err());
}

#[rstest]
fn test_database_lazy_load_failure_or_miss_leaves_cache_empty(#[values(false, true)] fail: bool) {
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    database.fail_persistence_io = fail;
    let instrument_id = audusd_sim().id;
    let synthetic_id = SyntheticInstrument::default().id;
    let mut cache = Cache::new(None, Some(Box::new(database)));
    for _ in 0..2 {
        let instrument = cache.load_instrument(&instrument_id);
        let synthetic = cache.load_synthetic(&synthetic_id);

        if fail {
            assert_eq!(instrument.unwrap_err().to_string(), "state I/O failed");
            assert_eq!(synthetic.unwrap_err().to_string(), "state I/O failed");
        } else {
            assert_eq!(instrument.unwrap(), None);
            assert_eq!(synthetic.unwrap().map(|value| value.id), None);
        }
    }

    assert_eq!(cache.instrument(&instrument_id), None);
    assert_eq!(cache.synthetic(&synthetic_id).map(|value| value.id), None);
    assert_eq!(calls.lock().instrument_loads, vec![instrument_id; 2]);
    assert_eq!(calls.lock().synthetic_loads, vec![synthetic_id; 2]);
}

#[rstest]
fn test_database_bulk_purge_failure_does_not_leave_partial_memory_purge() {
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    database.fail_delete_order_at = Some(2);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let mut orders = Vec::new();

    for index in 0..2 {
        let order = closed_order_in_cache(&mut cache, &instrument, &format!("O-PARTIAL-{index}"));
        let alias = VenueOrderId::new(format!("V-ALIAS-{index}"));
        cache
            .index_venue_order_id(&order.client_order_id(), &alias)
            .unwrap();
        orders.push((order, alias));
    }

    cache
        .purge_closed_orders(UnixNanos::from(u64::MAX), 0, true)
        .unwrap();
    let deleted = calls.lock().order_deletes.clone();

    assert_eq!(deleted.len(), orders.len());

    for (order, alias) in orders {
        assert!(!cache.order_exists(&order.client_order_id()));
        assert!(!cache.is_order_closed(&order.client_order_id()));
        assert_eq!(cache.client_order_id(&alias), None);
    }

    assert!(cache.check_integrity());
}

#[rstest]
fn test_database_operations_without_backing() {
    let mut cache = Cache::default();
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let synthetic = SyntheticInstrument::default();

    assert_eq!(cache.load_instrument(&instrument.id()).unwrap(), None);
    assert!(cache.load_synthetic(&synthetic.id).unwrap().is_none());
    cache.delete_actor(&ActorId::from("ACTOR-DB")).unwrap();
    cache
        .delete_strategy(&StrategyId::from("STRATEGY-DB"))
        .unwrap();
    cache.heartbeat(UnixNanos::from(123)).unwrap();
    cache
        .purge_order(ClientOrderId::from("O-MISSING"), true)
        .unwrap();
    cache
        .purge_position(PositionId::from("P-MISSING"), true)
        .unwrap();
}

type OrderClientClaimBatches = Arc<Mutex<Vec<Vec<(ClientOrderId, ClientId)>>>>;
type CacheDatabaseCalls = Arc<Mutex<CacheDatabaseCallLog>>;

#[derive(Default)]
struct CacheDatabaseCallLog {
    recovery_reads: Vec<&'static str>,
    metadata_writes: Vec<&'static str>,
    market_data_writes: Vec<&'static str>,
    instrument_loads: Vec<InstrumentId>,
    synthetic_loads: Vec<InstrumentId>,
    actor_deletes: Vec<ActorId>,
    strategy_deletes: Vec<StrategyId>,
    order_deletes: Vec<ClientOrderId>,
    position_deletes: Vec<PositionId>,
    account_event_deletes: Vec<(AccountId, String)>,
    heartbeats: Vec<UnixNanos>,
    actor_loads: Vec<ActorId>,
    strategy_loads: Vec<StrategyId>,
    actor_updates: Vec<(ActorId, AHashMap<String, Bytes>)>,
    strategy_updates: Vec<(StrategyId, AHashMap<String, Bytes>)>,
    order_snapshots: Vec<OrderAny>,
    position_updates: usize,
    position_snapshots: Vec<(Position, UnixNanos, Option<Money>)>,
    currencies: Vec<Currency>,
}

#[derive(Default)]
struct SnapshotBlobTestDatabase {
    instruments: AHashMap<InstrumentId, InstrumentAny>,
    synthetics: AHashMap<InstrumentId, SyntheticInstrument>,
    general: AHashMap<String, Bytes>,
    currencies: AHashMap<Ustr, Currency>,
    instrument_closes: Arc<Mutex<AHashMap<InstrumentId, InstrumentClose>>>,
    greeks: Arc<Mutex<AHashMap<InstrumentId, GreeksData>>>,
    yield_curves: Arc<Mutex<AHashMap<String, YieldCurve>>>,
    accounts: AHashMap<AccountId, AccountAny>,
    orders: AHashMap<ClientOrderId, OrderAny>,
    positions: AHashMap<PositionId, Position>,
    order_positions: AHashMap<ClientOrderId, PositionId>,
    order_clients: AHashMap<ClientOrderId, ClientId>,
    order_client_claims: OrderClientClaimBatches,
    actor_state: AHashMap<String, Bytes>,
    strategy_state: AHashMap<String, Bytes>,
    database_calls: CacheDatabaseCalls,
    fail_add: bool,
    fail_add_currency: bool,
    fail_flush: bool,
    fail_add_instrument_close: bool,
    fail_market_data: bool,
    fail_add_order: bool,
    fail_add_position: bool,
    fail_index_order_clients: bool,
    fail_index_order_position: bool,
    fail_update_order: bool,
    fail_update_position: bool,
    fail_persistence_io: bool,
    fail_delete_order_at: Option<usize>,
}

impl SnapshotBlobTestDatabase {
    fn with_general(key: String, value: Bytes) -> Self {
        let mut general = AHashMap::new();
        general.insert(key, value);

        Self {
            general,
            ..Default::default()
        }
    }

    fn with_position_oms(position: Position, oms_type: OmsType) -> Self {
        let position_id = position.id;
        let general = AHashMap::from([(
            super::position_oms_key(position_id),
            Bytes::from(serde_json::to_vec(&oms_type).unwrap()),
        )]);
        let positions = AHashMap::from([(position_id, position)]);

        Self {
            general,
            positions,
            ..Default::default()
        }
    }

    fn fail_add() -> Self {
        Self {
            fail_add: true,
            ..Default::default()
        }
    }

    fn fail_add_instrument_close() -> Self {
        Self {
            fail_add_instrument_close: true,
            ..Default::default()
        }
    }

    fn fail_add_order() -> Self {
        Self {
            fail_add_order: true,
            ..Default::default()
        }
    }

    fn fail_add_position() -> Self {
        Self {
            fail_add_position: true,
            ..Default::default()
        }
    }

    fn fail_index_order_position() -> Self {
        Self {
            fail_index_order_position: true,
            ..Default::default()
        }
    }

    fn order_client_claim_recorder(
        fail_index_order_clients: bool,
    ) -> (Self, OrderClientClaimBatches) {
        let order_client_claims = Arc::new(Mutex::new(Vec::new()));

        (
            Self {
                order_client_claims: order_client_claims.clone(),
                fail_index_order_clients,
                ..Default::default()
            },
            order_client_claims,
        )
    }

    fn database_recorder() -> (Self, CacheDatabaseCalls) {
        let database_calls = Arc::new(Mutex::new(CacheDatabaseCallLog::default()));

        (
            Self {
                database_calls: database_calls.clone(),
                ..Default::default()
            },
            database_calls,
        )
    }

    fn fail_flush() -> Self {
        Self {
            fail_flush: true,
            ..Default::default()
        }
    }

    fn fail_persistence_io() -> Self {
        Self {
            fail_persistence_io: true,
            ..Default::default()
        }
    }

    fn fail_update_order() -> Self {
        Self {
            fail_update_order: true,
            ..Default::default()
        }
    }

    fn fail_update_position() -> Self {
        Self {
            fail_update_position: true,
            ..Default::default()
        }
    }
}

#[async_trait::async_trait]
impl CacheDatabaseAdapter for SnapshotBlobTestDatabase {
    fn close(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        if self.fail_flush {
            anyhow::bail!("flush failed");
        }

        Ok(())
    }

    async fn load_all(&self) -> anyhow::Result<CacheMap> {
        self.database_calls.lock().recovery_reads.push("load_all");
        Ok(CacheMap {
            currencies: self.currencies.clone(),
            instrument_closes: self.instrument_closes.lock().clone(),
            greeks: self.greeks.lock().clone(),
            yield_curves: self.yield_curves.lock().clone(),
            accounts: self.accounts.clone(),
            orders: self.orders.clone(),
            positions: self.positions.clone(),
            ..Default::default()
        })
    }

    fn load(&self) -> anyhow::Result<AHashMap<String, Bytes>> {
        self.database_calls.lock().recovery_reads.push("load");
        Ok(self.general.clone())
    }

    async fn load_currencies(&self) -> anyhow::Result<AHashMap<Ustr, Currency>> {
        Ok(self.currencies.clone())
    }

    async fn load_instruments(&self) -> anyhow::Result<AHashMap<InstrumentId, InstrumentAny>> {
        Ok(AHashMap::new())
    }

    async fn load_instrument_closes(
        &self,
    ) -> anyhow::Result<AHashMap<InstrumentId, InstrumentClose>> {
        Ok(self.instrument_closes.lock().clone())
    }

    async fn load_synthetics(&self) -> anyhow::Result<AHashMap<InstrumentId, SyntheticInstrument>> {
        Ok(AHashMap::new())
    }

    async fn load_accounts(&self) -> anyhow::Result<AHashMap<AccountId, AccountAny>> {
        Ok(self.accounts.clone())
    }

    async fn load_orders(&self) -> anyhow::Result<AHashMap<ClientOrderId, OrderAny>> {
        Ok(self.orders.clone())
    }

    async fn load_positions(&self) -> anyhow::Result<AHashMap<PositionId, Position>> {
        Ok(self.positions.clone())
    }

    fn load_index_order_position(&self) -> anyhow::Result<AHashMap<ClientOrderId, PositionId>> {
        Ok(self.order_positions.clone())
    }

    fn load_index_order_client(&self) -> anyhow::Result<AHashMap<ClientOrderId, ClientId>> {
        Ok(self.order_clients.clone())
    }

    async fn load_currency(&self, _code: &Ustr) -> anyhow::Result<Option<Currency>> {
        Ok(None)
    }

    async fn load_instrument(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<InstrumentAny>> {
        self.database_calls
            .lock()
            .instrument_loads
            .push(*instrument_id);
        anyhow::ensure!(!self.fail_persistence_io, "state I/O failed");
        Ok(self.instruments.get(instrument_id).cloned())
    }

    fn load_instrument_sync(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<InstrumentAny>> {
        self.database_calls
            .lock()
            .instrument_loads
            .push(*instrument_id);
        anyhow::ensure!(!self.fail_persistence_io, "state I/O failed");
        Ok(self.instruments.get(instrument_id).cloned())
    }

    async fn load_synthetic(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<SyntheticInstrument>> {
        self.database_calls
            .lock()
            .synthetic_loads
            .push(*instrument_id);
        anyhow::ensure!(!self.fail_persistence_io, "state I/O failed");
        Ok(self.synthetics.get(instrument_id).cloned())
    }

    fn load_synthetic_sync(
        &self,
        instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<SyntheticInstrument>> {
        self.database_calls
            .lock()
            .synthetic_loads
            .push(*instrument_id);
        anyhow::ensure!(!self.fail_persistence_io, "state I/O failed");
        Ok(self.synthetics.get(instrument_id).cloned())
    }

    async fn load_account(&self, _account_id: &AccountId) -> anyhow::Result<Option<AccountAny>> {
        Ok(None)
    }

    async fn load_order(
        &self,
        _client_order_id: &ClientOrderId,
    ) -> anyhow::Result<Option<OrderAny>> {
        Ok(None)
    }

    async fn load_position(&self, _position_id: &PositionId) -> anyhow::Result<Option<Position>> {
        Ok(None)
    }

    fn load_actor(&self, actor_id: &ActorId) -> anyhow::Result<AHashMap<String, Bytes>> {
        self.database_calls.lock().actor_loads.push(*actor_id);

        if self.fail_persistence_io {
            anyhow::bail!("state I/O failed");
        }

        Ok(self.actor_state.clone())
    }

    fn load_strategy(&self, strategy_id: &StrategyId) -> anyhow::Result<AHashMap<String, Bytes>> {
        self.database_calls.lock().strategy_loads.push(*strategy_id);

        if self.fail_persistence_io {
            anyhow::bail!("state I/O failed");
        }

        Ok(self.strategy_state.clone())
    }

    fn load_signals(&self, _name: &str) -> anyhow::Result<Vec<Signal>> {
        Ok(Vec::new())
    }

    fn load_custom_data(&self, _data_type: &DataType) -> anyhow::Result<Vec<CustomData>> {
        Ok(Vec::new())
    }

    fn load_order_snapshot(
        &self,
        _client_order_id: &ClientOrderId,
    ) -> anyhow::Result<Option<OrderSnapshot>> {
        Ok(None)
    }

    fn load_position_snapshot(
        &self,
        _position_id: &PositionId,
    ) -> anyhow::Result<Option<PositionSnapshot>> {
        Ok(None)
    }

    fn load_quotes(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<QuoteTick>> {
        Ok(Vec::new())
    }

    fn load_trades(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<TradeTick>> {
        Ok(Vec::new())
    }

    fn load_funding_rates(
        &self,
        _instrument_id: &InstrumentId,
    ) -> anyhow::Result<Vec<FundingRateUpdate>> {
        Ok(Vec::new())
    }

    fn load_bars(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<Bar>> {
        Ok(Vec::new())
    }

    fn add(&self, _key: String, _value: Bytes) -> anyhow::Result<()> {
        self.database_calls.lock().metadata_writes.push("add");
        anyhow::ensure!(!self.fail_persistence_io, "metadata persistence failed");

        if self.fail_add {
            anyhow::bail!("add failed");
        }

        Ok(())
    }

    fn add_currency(&self, currency: &Currency) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .metadata_writes
            .push("add_currency");
        anyhow::ensure!(!self.fail_persistence_io, "metadata persistence failed");

        if self.fail_add_currency {
            anyhow::bail!("add_currency failed");
        }

        self.database_calls.lock().currencies.push(*currency);
        Ok(())
    }

    fn add_instrument(&self, _instrument: &InstrumentAny) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .metadata_writes
            .push("add_instrument");
        anyhow::ensure!(!self.fail_persistence_io, "metadata persistence failed");
        Ok(())
    }

    fn add_instrument_close(&self, close: &InstrumentClose) -> anyhow::Result<()> {
        if self.fail_add_instrument_close {
            anyhow::bail!("add instrument close failed");
        }

        self.instrument_closes
            .lock()
            .insert(close.instrument_id, *close);
        Ok(())
    }

    fn add_synthetic(&self, _synthetic: &SyntheticInstrument) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .metadata_writes
            .push("add_synthetic");
        anyhow::ensure!(!self.fail_persistence_io, "metadata persistence failed");
        Ok(())
    }

    fn add_account(&self, _account: &AccountAny) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .metadata_writes
            .push("add_account");
        anyhow::ensure!(!self.fail_persistence_io, "metadata persistence failed");
        Ok(())
    }

    fn add_order(&self, _order: &OrderAny, _client_id: Option<ClientId>) -> anyhow::Result<()> {
        if self.fail_add_order {
            anyhow::bail!("add order failed");
        }

        Ok(())
    }

    fn add_order_snapshot(&self, _snapshot: &OrderSnapshot) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_position(&self, _position: &Position) -> anyhow::Result<()> {
        if self.fail_add_position {
            anyhow::bail!("add position failed");
        }

        Ok(())
    }

    fn add_position_snapshot(&self, _snapshot: &PositionSnapshot) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_order_book(&self, _order_book: &OrderBook) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .market_data_writes
            .push("add_order_book");
        anyhow::ensure!(!self.fail_market_data, "market-data persistence failed");
        Ok(())
    }

    fn add_signal(&self, _signal: &Signal) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_custom_data(&self, _data: &CustomData) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_quote(&self, _quote: &QuoteTick) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .market_data_writes
            .push("add_quote");
        anyhow::ensure!(!self.fail_market_data, "market-data persistence failed");
        Ok(())
    }

    fn add_trade(&self, _trade: &TradeTick) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .market_data_writes
            .push("add_trade");
        anyhow::ensure!(!self.fail_market_data, "market-data persistence failed");
        Ok(())
    }

    fn add_funding_rate(&self, _funding_rate: &FundingRateUpdate) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .market_data_writes
            .push("add_funding_rate");
        anyhow::ensure!(!self.fail_market_data, "market-data persistence failed");
        Ok(())
    }

    fn add_bar(&self, _bar: &Bar) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .market_data_writes
            .push("add_bar");
        anyhow::ensure!(!self.fail_market_data, "market-data persistence failed");
        Ok(())
    }

    fn add_greeks(&self, greeks: &GreeksData) -> anyhow::Result<()> {
        if self.fail_market_data {
            anyhow::bail!("add greeks failed");
        }

        self.greeks
            .lock()
            .insert(greeks.instrument_id, greeks.clone());
        Ok(())
    }

    fn add_yield_curve(&self, curve: &YieldCurve) -> anyhow::Result<()> {
        if self.fail_market_data {
            anyhow::bail!("add yield curve failed");
        }

        self.yield_curves
            .lock()
            .insert(curve.curve_name.clone(), curve.clone());
        Ok(())
    }

    fn delete_actor(&self, id: &ActorId) -> anyhow::Result<()> {
        self.database_calls.lock().actor_deletes.push(*id);
        anyhow::ensure!(!self.fail_persistence_io, "state I/O failed");
        Ok(())
    }

    fn delete_strategy(&self, id: &StrategyId) -> anyhow::Result<()> {
        self.database_calls.lock().strategy_deletes.push(*id);
        anyhow::ensure!(!self.fail_persistence_io, "state I/O failed");
        Ok(())
    }

    fn delete_order(&self, id: &ClientOrderId) -> anyhow::Result<()> {
        let count = {
            let mut calls = self.database_calls.lock();
            calls.order_deletes.push(*id);
            calls.order_deletes.len()
        };

        anyhow::ensure!(
            !self.fail_persistence_io && self.fail_delete_order_at != Some(count),
            "state I/O failed"
        );
        Ok(())
    }

    fn delete_position(&self, id: &PositionId) -> anyhow::Result<()> {
        self.database_calls.lock().position_deletes.push(*id);
        anyhow::ensure!(!self.fail_persistence_io, "state I/O failed");
        Ok(())
    }

    fn delete_account_event(&self, account_id: &AccountId, event_id: &str) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .account_event_deletes
            .push((*account_id, event_id.to_string()));
        anyhow::ensure!(!self.fail_persistence_io, "state I/O failed");
        Ok(())
    }

    fn index_venue_order_id(
        &self,
        _client_order_id: ClientOrderId,
        _venue_order_id: VenueOrderId,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn index_order_position(
        &self,
        _client_order_id: ClientOrderId,
        _position_id: PositionId,
    ) -> anyhow::Result<()> {
        if self.fail_index_order_position {
            anyhow::bail!("index order position failed");
        }

        Ok(())
    }

    fn index_order_clients(&self, claims: &[(ClientOrderId, ClientId)]) -> anyhow::Result<()> {
        self.order_client_claims.lock().push(claims.to_vec());

        if self.fail_index_order_clients {
            anyhow::bail!("index order clients failed");
        }

        Ok(())
    }

    fn update_actor(
        &self,
        actor_id: &ActorId,
        state: &AHashMap<String, Bytes>,
    ) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .actor_updates
            .push((*actor_id, state.clone()));

        if self.fail_persistence_io {
            anyhow::bail!("state I/O failed");
        }

        Ok(())
    }

    fn update_strategy(
        &self,
        strategy_id: &StrategyId,
        state: &AHashMap<String, Bytes>,
    ) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .strategy_updates
            .push((*strategy_id, state.clone()));

        if self.fail_persistence_io {
            anyhow::bail!("state I/O failed");
        }

        Ok(())
    }

    fn update_account(&self, _account: &AccountAny) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .metadata_writes
            .push("update_account");
        anyhow::ensure!(!self.fail_persistence_io, "metadata persistence failed");
        Ok(())
    }

    fn update_order(&self, _order_event: &OrderEventAny) -> anyhow::Result<()> {
        if self.fail_update_order {
            anyhow::bail!("update order failed");
        }

        Ok(())
    }

    fn update_position(&self, _position: &Position) -> anyhow::Result<()> {
        self.database_calls.lock().position_updates += 1;

        if self.fail_update_position {
            anyhow::bail!("update position failed");
        }

        Ok(())
    }

    fn snapshot_order_state(&self, order: &OrderAny) -> anyhow::Result<()> {
        self.database_calls
            .lock()
            .order_snapshots
            .push(order.clone());

        if self.fail_persistence_io {
            anyhow::bail!("state I/O failed");
        }

        Ok(())
    }

    fn snapshot_position_state(
        &self,
        position: &Position,
        ts_snapshot: UnixNanos,
        unrealized_pnl: Option<Money>,
    ) -> anyhow::Result<()> {
        self.database_calls.lock().position_snapshots.push((
            position.clone(),
            ts_snapshot,
            unrealized_pnl,
        ));

        if self.fail_persistence_io {
            anyhow::bail!("state I/O failed");
        }

        Ok(())
    }

    fn heartbeat(&self, timestamp: UnixNanos) -> anyhow::Result<()> {
        self.database_calls.lock().heartbeats.push(timestamp);
        anyhow::ensure!(!self.fail_persistence_io, "state I/O failed");
        Ok(())
    }
}

#[rstest]
fn test_component_and_state_snapshots_without_database_are_noops() {
    let mut cache = Cache::default();
    let actor_id = ActorId::from("ACTOR-NO-DATABASE");
    let strategy_id = StrategyId::from("S-NO-DATABASE");
    let state = IndexMap::from([("key".to_string(), vec![1, 2, 3])]);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let position = snapshot_test_position();

    assert_eq!(cache.load_actor_state(&actor_id).unwrap(), None);
    assert_eq!(cache.load_strategy_state(&strategy_id).unwrap(), None);
    cache.update_actor_state(&actor_id, &state).unwrap();
    cache.update_strategy_state(&strategy_id, &state).unwrap();
    cache.snapshot_order_state(&order).unwrap();
    cache
        .snapshot_position_state(
            &position,
            UnixNanos::from(1),
            Some(Money::from("1.00 USD")),
            None,
        )
        .unwrap();
}

#[rstest]
fn test_component_and_state_snapshots_forward_exact_values() {
    let (mut database, calls) = SnapshotBlobTestDatabase::database_recorder();
    database.actor_state = AHashMap::from([
        ("actor-a".to_string(), Bytes::from_static(&[1, 2])),
        ("actor-b".to_string(), Bytes::from_static(&[3, 4])),
    ]);
    database.strategy_state = AHashMap::from([
        ("strategy-a".to_string(), Bytes::from_static(&[5, 6])),
        ("strategy-b".to_string(), Bytes::from_static(&[7, 8])),
    ]);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let actor_id = ActorId::from("ACTOR-STATE");
    let strategy_id = StrategyId::from("S-STATE");
    let actor_update = IndexMap::from([
        ("actor-c".to_string(), vec![9, 10]),
        ("actor-d".to_string(), vec![11, 12]),
    ]);
    let strategy_update = IndexMap::from([
        ("strategy-c".to_string(), vec![13, 14]),
        ("strategy-d".to_string(), vec![15, 16]),
    ]);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .client_order_id(ClientOrderId::from("O-STATE-SNAPSHOT"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let open_position = snapshot_test_position();
    let mut closed_position = open_position.clone();
    closed_position.id = PositionId::from("P-STATE-CLOSED");
    closed_position.side = PositionSide::Flat;
    closed_position.ts_closed = Some(UnixNanos::from(20));
    let open_snapshot_ts = UnixNanos::from(21);
    let closed_snapshot_ts = UnixNanos::from(22);
    let open_pnl = Money::from("1.25 USD");
    let closed_pnl = Money::from("2.50 USD");

    let loaded_actor = cache.load_actor_state(&actor_id).unwrap().unwrap();
    let loaded_strategy = cache.load_strategy_state(&strategy_id).unwrap().unwrap();
    cache.update_actor_state(&actor_id, &actor_update).unwrap();
    cache
        .update_strategy_state(&strategy_id, &strategy_update)
        .unwrap();
    cache.snapshot_order_state(&order).unwrap();
    cache
        .snapshot_position_state(&open_position, open_snapshot_ts, Some(open_pnl), None)
        .unwrap();
    cache
        .snapshot_position_state(
            &closed_position,
            UnixNanos::from(23),
            Some(Money::from("3.75 USD")),
            None,
        )
        .unwrap();
    cache
        .snapshot_position_state(
            &closed_position,
            closed_snapshot_ts,
            Some(closed_pnl),
            Some(false),
        )
        .unwrap();

    assert_eq!(loaded_actor.len(), 2);
    assert_eq!(loaded_actor.get("actor-a"), Some(&vec![1, 2]));
    assert_eq!(loaded_actor.get("actor-b"), Some(&vec![3, 4]));
    assert_eq!(loaded_strategy.len(), 2);
    assert_eq!(loaded_strategy.get("strategy-a"), Some(&vec![5, 6]));
    assert_eq!(loaded_strategy.get("strategy-b"), Some(&vec![7, 8]));

    let calls = calls.lock();
    assert_eq!(calls.actor_loads, vec![actor_id]);
    assert_eq!(calls.strategy_loads, vec![strategy_id]);
    assert_eq!(
        calls.actor_updates,
        vec![(
            actor_id,
            AHashMap::from([
                ("actor-c".to_string(), Bytes::from_static(&[9, 10])),
                ("actor-d".to_string(), Bytes::from_static(&[11, 12])),
            ]),
        )]
    );
    assert_eq!(
        calls.strategy_updates,
        vec![(
            strategy_id,
            AHashMap::from([
                ("strategy-c".to_string(), Bytes::from_static(&[13, 14]),),
                ("strategy-d".to_string(), Bytes::from_static(&[15, 16]),),
            ]),
        )]
    );
    assert_eq!(calls.order_snapshots.len(), 1);
    assert_eq!(
        serde_json::to_value(&calls.order_snapshots[0]).unwrap(),
        serde_json::to_value(&order).unwrap()
    );
    assert_eq!(calls.position_snapshots.len(), 2);

    let (recorded_open_position, recorded_open_ts, recorded_open_pnl) =
        &calls.position_snapshots[0];
    assert_eq!(
        serde_json::to_value(recorded_open_position).unwrap(),
        serde_json::to_value(&open_position).unwrap()
    );
    assert_eq!(recorded_open_ts, &open_snapshot_ts);
    assert_eq!(recorded_open_pnl, &Some(open_pnl));

    let (recorded_closed_position, recorded_closed_ts, recorded_closed_pnl) =
        &calls.position_snapshots[1];
    assert_eq!(
        serde_json::to_value(recorded_closed_position).unwrap(),
        serde_json::to_value(&closed_position).unwrap()
    );
    assert_eq!(recorded_closed_ts, &closed_snapshot_ts);
    assert_eq!(recorded_closed_pnl, &Some(closed_pnl));
}

#[rstest]
fn test_component_reads_fail_and_state_writes_are_best_effort() {
    let mut cache = Cache::new(
        None,
        Some(Box::new(SnapshotBlobTestDatabase::fail_persistence_io())),
    );

    let actor_id = ActorId::from("ACTOR-STATE-ERROR");
    let strategy_id = StrategyId::from("S-STATE-ERROR");
    let state = IndexMap::from([("key".to_string(), vec![1, 2, 3])]);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let position = snapshot_test_position();

    assert_eq!(
        cache.load_actor_state(&actor_id).unwrap_err().to_string(),
        "state I/O failed"
    );
    assert_eq!(
        cache
            .load_strategy_state(&strategy_id)
            .unwrap_err()
            .to_string(),
        "state I/O failed"
    );
    cache.update_actor_state(&actor_id, &state).unwrap();
    cache.update_strategy_state(&strategy_id, &state).unwrap();
    cache.snapshot_order_state(&order).unwrap();
    cache
        .snapshot_position_state(
            &position,
            UnixNanos::from(1),
            Some(Money::from("1.00 USD")),
            None,
        )
        .unwrap();
}

#[rstest]
fn test_claim_order_clients_persists_one_batch_and_is_idempotent(audusd_sim: CurrencyPair) {
    let (database, recorded_claims) = SnapshotBlobTestDatabase::order_client_claim_recorder(false);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let client_id = ClientId::from("CLIENT-B");
    let order_1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(ClientOrderId::from("O-CLAIM-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let order_2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(ClientOrderId::from("O-CLAIM-002"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();

    let claims = [
        (order_1.client_order_id(), client_id),
        (order_2.client_order_id(), client_id),
        (order_1.client_order_id(), client_id),
    ];

    cache.add_order(order_1.clone(), None, None, false).unwrap();
    cache.add_order(order_2.clone(), None, None, false).unwrap();

    cache.claim_order_clients(&claims).unwrap();
    cache.claim_order_clients(&claims).unwrap();

    assert_eq!(
        cache.client_id(&order_1.client_order_id()).copied(),
        Some(client_id),
    );
    assert_eq!(
        cache.client_id(&order_2.client_order_id()).copied(),
        Some(client_id),
    );
    assert_eq!(
        recorded_claims.lock().as_slice(),
        &[vec![
            (order_1.client_order_id(), client_id),
            (order_2.client_order_id(), client_id),
        ]],
    );
}

#[rstest]
fn test_claim_order_clients_rejects_conflict_without_partial_commit(audusd_sim: CurrencyPair) {
    let (database, recorded_claims) = SnapshotBlobTestDatabase::order_client_claim_recorder(false);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let existing_client_id = ClientId::from("CLIENT-A");
    let claimant_client_id = ClientId::from("CLIENT-B");
    let order_1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(ClientOrderId::from("O-CONFLICT-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let order_2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(ClientOrderId::from("O-CONFLICT-002"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();

    cache.add_order(order_1.clone(), None, None, false).unwrap();
    cache
        .add_order(order_2.clone(), None, Some(existing_client_id), false)
        .unwrap();

    let error = cache
        .claim_order_clients(&[
            (order_1.client_order_id(), claimant_client_id),
            (order_2.client_order_id(), claimant_client_id),
        ])
        .unwrap_err();

    assert!(error.to_string().contains("already claimed"));
    assert_eq!(cache.client_id(&order_1.client_order_id()), None);
    assert_eq!(
        cache.client_id(&order_2.client_order_id()).copied(),
        Some(existing_client_id),
    );
    assert!(recorded_claims.lock().is_empty());
}

#[rstest]
fn test_claim_order_clients_rejects_invalid_batch_without_mutation(audusd_sim: CurrencyPair) {
    let (database, recorded_claims) = SnapshotBlobTestDatabase::order_client_claim_recorder(false);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let client_a = ClientId::from("CLIENT-A");
    let client_b = ClientId::from("CLIENT-B");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(ClientOrderId::from("O-INVALID-BATCH-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    cache.add_order(order.clone(), None, None, false).unwrap();

    let conflicting_batch_error = cache
        .claim_order_clients(&[
            (order.client_order_id(), client_a),
            (order.client_order_id(), client_b),
        ])
        .unwrap_err();
    let missing_order_error = cache
        .claim_order_clients(&[
            (order.client_order_id(), client_a),
            (ClientOrderId::from("O-MISSING"), client_a),
        ])
        .unwrap_err();

    assert!(conflicting_batch_error.to_string().contains("Conflicting"));
    assert!(missing_order_error.to_string().contains("order not found"));
    assert_eq!(cache.client_id(&order.client_order_id()), None);
    assert!(recorded_claims.lock().is_empty());
}

#[rstest]
fn test_claim_order_clients_database_error_keeps_claims_in_memory(audusd_sim: CurrencyPair) {
    let (database, recorded_claims) = SnapshotBlobTestDatabase::order_client_claim_recorder(true);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let client_id = ClientId::from("CLIENT-B");
    let order_1 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(ClientOrderId::from("O-DB-FAIL-001"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let order_2 = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim.id)
        .client_order_id(ClientOrderId::from("O-DB-FAIL-002"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();

    let claims = [
        (order_1.client_order_id(), client_id),
        (order_2.client_order_id(), client_id),
    ];

    cache.add_order(order_1.clone(), None, None, false).unwrap();
    cache.add_order(order_2.clone(), None, None, false).unwrap();

    cache.claim_order_clients(&claims).unwrap();

    assert_eq!(
        cache.client_id(&order_1.client_order_id()),
        Some(&client_id)
    );
    assert_eq!(
        cache.client_id(&order_2.client_order_id()),
        Some(&client_id)
    );
    assert_eq!(recorded_claims.lock().as_slice(), &[claims.to_vec()]);
}

#[rstest]
fn test_add_order_commits_memory_when_database_add_fails(audusd_sim: CurrencyPair) {
    let database = SnapshotBlobTestDatabase::fail_add_order();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();

    cache.add_order(order.clone(), None, None, false).unwrap();

    let cached = cache.order(&client_order_id).unwrap();
    assert_eq!(
        serde_json::to_value(&*cached).unwrap(),
        serde_json::to_value(&order).unwrap(),
    );
    drop(cached);
    assert!(cache.index.orders.contains(&client_order_id));
    assert!(cache.index.orders_active_local.contains(&client_order_id));
    assert_eq!(
        cache.index.order_strategy.get(&client_order_id),
        Some(&order.strategy_id()),
    );
    assert!(
        cache
            .index
            .venue_orders
            .get(&audusd_sim.id.venue)
            .unwrap()
            .contains(&client_order_id)
    );
    assert!(
        cache
            .index
            .instrument_orders
            .get(&audusd_sim.id)
            .unwrap()
            .contains(&client_order_id)
    );
    assert!(
        cache
            .index
            .strategy_orders
            .get(&order.strategy_id())
            .unwrap()
            .contains(&client_order_id)
    );
    assert!(cache.check_integrity());
}

#[rstest]
fn test_add_order_replacement_commits_indexes_when_database_add_fails(audusd_sim: CurrencyPair) {
    let old_instrument_id = audusd_sim.id;
    let new_instrument_id = InstrumentId::from("EUR/USD.OTHER");
    let client_order_id = ClientOrderId::from("O-REPLACE-DB-FAIL");
    let old_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(old_instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let replacement = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(new_instrument_id)
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(200_000))
        .build();
    let mut cache = Cache::default();
    cache.add_order(old_order, None, None, false).unwrap();
    let original_cell = cache.orders.get(&client_order_id).unwrap().clone();
    cache.database = Some(Box::new(SnapshotBlobTestDatabase::fail_add_order()));

    cache.add_order(replacement, None, None, true).unwrap();

    assert_eq!(
        original_cell.as_ptr(),
        cache.orders.get(&client_order_id).unwrap().as_ptr(),
    );
    assert!(
        cache
            .orders(None, Some(&old_instrument_id), None, None, None)
            .is_empty()
    );
    assert_eq!(
        cache
            .orders(None, Some(&new_instrument_id), None, None, None)
            .len(),
        1,
    );
    assert_eq!(
        cache.order(&client_order_id).unwrap().instrument_id(),
        new_instrument_id,
    );
    assert!(cache.check_integrity());
}

#[rstest]
fn test_add_order_commits_position_indexes_when_database_index_fails(audusd_sim: CurrencyPair) {
    let database = SnapshotBlobTestDatabase::fail_index_order_position();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    let position_id = PositionId::new("P-INDEX-FAILURE");

    cache
        .add_order(order.clone(), Some(position_id), None, false)
        .unwrap();

    assert_eq!(cache.position_id(&client_order_id), Some(&position_id));
    // `OrderAny` compares on `client_order_id` alone, so compare structurally.
    let related = cache.orders_for_position(&position_id);
    assert_eq!(related.len(), 1);
    assert_eq!(
        serde_json::to_value(&*related[0]).unwrap(),
        serde_json::to_value(&order).unwrap(),
    );
    assert_eq!(
        cache.index.position_strategy.get(&position_id),
        Some(&order.strategy_id()),
    );
    assert!(
        cache
            .index
            .venue_positions
            .get(&audusd_sim.id.venue)
            .unwrap()
            .contains(&position_id)
    );
    assert!(
        cache
            .index
            .strategy_positions
            .get(&order.strategy_id())
            .unwrap()
            .contains(&position_id)
    );
}

#[rstest]
fn test_add_position_commits_memory_when_database_add_fails(audusd_sim: CurrencyPair) {
    let database = SnapshotBlobTestDatabase::fail_add_position();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-ADD-POSITION-FAILURE")),
        Some(PositionId::new("P-ADD-POSITION-FAILURE")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());
    let position_id = position.id;

    cache.add_position(&position, OmsType::Netting).unwrap();

    let cached = cache.position(&position_id).unwrap();
    assert_eq!(
        serde_json::to_value(&*cached).unwrap(),
        serde_json::to_value(&position).unwrap(),
    );
    drop(cached);
    assert!(
        cache
            .position_ids(Some(&position.instrument_id.venue), None, None, None)
            .contains(&position_id)
    );
    assert!(
        cache
            .position_ids(None, Some(&position.instrument_id), None, None)
            .contains(&position_id)
    );
    assert!(
        cache
            .position_ids(None, None, None, Some(&position.account_id))
            .contains(&position_id)
    );
    let key = super::position_oms_key(position_id);
    assert_eq!(
        cache.get(&key).unwrap(),
        Some(&Bytes::from(serde_json::to_vec(&OmsType::Netting).unwrap())),
    );
}

/// Pins the earliest persistence boundary in `add_position_inner`: `index_order_position` is
/// its FIRST database call, so every memory mutation must already be committed when it fails.
#[rstest]
fn test_add_position_commits_memory_when_database_index_fails(audusd_sim: CurrencyPair) {
    let database = SnapshotBlobTestDatabase::fail_index_order_position();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-INDEX-FAILURE")),
        Some(PositionId::new("P-INDEX-FAILURE")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let position = Position::new(&instrument, fill.into());
    let position_id = position.id;

    cache.add_position(&position, OmsType::Netting).unwrap();

    let cached = cache.position(&position_id).unwrap();
    assert_eq!(
        serde_json::to_value(&*cached).unwrap(),
        serde_json::to_value(&position).unwrap(),
    );
    drop(cached);
    // The opening-order relationship in both directions.
    assert_eq!(
        cache.position_id(&position.opening_order_id),
        Some(&position_id),
    );
    assert!(
        cache
            .index
            .position_orders
            .get(&position_id)
            .unwrap()
            .contains(&position.opening_order_id)
    );
    assert_eq!(
        cache.index.position_strategy.get(&position_id),
        Some(&position.strategy_id),
    );
    assert!(
        cache
            .position_ids(Some(&position.instrument_id.venue), None, None, None)
            .contains(&position_id)
    );
    assert!(
        cache
            .position_ids(None, Some(&position.instrument_id), None, None)
            .contains(&position_id)
    );
    assert!(
        cache
            .position_ids(None, None, Some(&position.strategy_id), None)
            .contains(&position_id)
    );
    assert!(
        cache
            .position_ids(None, None, None, Some(&position.account_id))
            .contains(&position_id)
    );
    let key = super::position_oms_key(position_id);
    assert_eq!(
        cache.get(&key).unwrap(),
        Some(&Bytes::from(serde_json::to_vec(&OmsType::Netting).unwrap())),
    );
}

#[rstest]
fn test_replace_order_commits_canonical_state_when_database_update_fails(audusd_sim: CurrencyPair) {
    let database = SnapshotBlobTestDatabase::fail_update_order();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();
    let mut replacement = order;
    let submitted = TestOrderEventStubs::submitted(&replacement, AccountId::new("SIM-001"));
    replacement.apply(submitted).unwrap();

    cache.replace_order(&replacement).unwrap();

    let cached = cache.order(&client_order_id).unwrap();
    assert_eq!(
        serde_json::to_value(&*cached).unwrap(),
        serde_json::to_value(&replacement).unwrap(),
    );
    assert_eq!(cached.status(), OrderStatus::Submitted);
}

#[rstest]
fn test_update_order_commits_canonical_state_when_database_update_fails() {
    let database = SnapshotBlobTestDatabase::fail_update_order();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim().id())
        .client_order_id(ClientOrderId::from("O-DATABASE-FAILURE"))
        .quantity(Quantity::from(100_000))
        .build();
    let client_order_id = order.client_order_id();
    cache.add_order(order.clone(), None, None, false).unwrap();
    let submitted = TestOrderEventStubs::submitted(&order, AccountId::from("SIM-001"));

    let updated = cache.update_order(&submitted);

    assert!(updated.is_ok());
    let canonical = cache.order(&client_order_id).unwrap();
    assert_eq!(canonical.status(), OrderStatus::Submitted);
    assert_eq!(canonical.last_event(), &submitted);
}

#[rstest]
fn test_update_position_commits_canonical_state_when_database_update_fails() {
    let database = SnapshotBlobTestDatabase::fail_update_position();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::new("T-DATABASE-OPEN")),
        Some(PositionId::new("P-DATABASE-FAILURE")),
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    let mut closed = Position::new(&instrument, fill.into());
    let position_id = closed.id;
    cache.add_position(&closed, OmsType::Netting).unwrap();
    let closing_order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .build();
    let closing_fill = TestOrderEventStubs::filled(
        &closing_order,
        &instrument,
        Some(TradeId::new("T-DATABASE-CLOSE")),
        Some(position_id),
        Some(Price::from("1.00010")),
        None,
        None,
        None,
        None,
        None,
    );
    closed.apply(&closing_fill.into());

    cache.update_position(&closed).unwrap();

    // `Position` equality compares only the ID, so the canonical value is pinned by
    // structural comparison. Fields such as `quantity`, `realized_pnl` and `adjustments`
    // can otherwise change without adding an event or reopening the position.
    let cached = cache.position(&position_id).unwrap();
    assert_eq!(
        serde_json::to_value(&*cached).unwrap(),
        serde_json::to_value(&closed).unwrap(),
    );
    assert!(cached.is_closed());
    assert!(cache.is_position_closed(&position_id));
    assert!(!cache.is_position_open(&position_id));
}

#[rstest]
fn test_update_position_from_instrument_close_returns_position_when_database_update_fails() {
    let database = SnapshotBlobTestDatabase::fail_update_position();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let instrument = InstrumentAny::BinaryOption(binary_option());
    cache.add_instrument(instrument.clone()).unwrap();
    let fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .trade_id(TradeId::new("T-SETTLE"))
        .last_qty(Quantity::from("10.00"))
        .last_px(Price::from("0.400"))
        .currency(Currency::USDC())
        .position_id(PositionId::new("P-SETTLE"))
        .build();
    let position = Position::new(&instrument, fill);
    cache.add_position(&position, OmsType::Netting).unwrap();

    let close = InstrumentClose::new(
        instrument.id(),
        Price::from("1.000"),
        InstrumentCloseType::ContractExpired,
        UnixNanos::from(300),
        UnixNanos::from(301),
    );

    let settled = cache
        .update_position_from_instrument_close(position.id, close)
        .unwrap();

    assert_eq!(settled.id, position.id);
    assert_eq!(settled.realized_pnl, Some(Money::from("6.00 USDC")));
    assert!(cache.position(&position.id).unwrap().is_settled());
    assert!(cache.is_position_closed(&position.id));
}

#[rstest]
fn test_update_position_from_fill_commits_canonical_state_when_database_update_fails() {
    let database = SnapshotBlobTestDatabase::fail_update_position();
    let mut cache = Cache::new(None, Some(Box::new(database)));
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let opening_fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::new("O-IN-PLACE-DATABASE-OPEN"))
        .trade_id(TradeId::new("T-IN-PLACE-DATABASE-OPEN"))
        .position_id(PositionId::new("P-IN-PLACE-DATABASE-FAILURE"))
        .last_px(Price::from("1.00000"))
        .liquidity_side(LiquiditySide::Maker)
        .commission(Money::from("2 USD"))
        .build();
    let position = Position::new(&instrument, opening_fill);
    let position_id = position.id;
    cache.add_position(&position, OmsType::Netting).unwrap();
    let closing_fill = OrderFilledSpec::builder()
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::new("O-IN-PLACE-DATABASE-CLOSE"))
        .trade_id(TradeId::new("T-IN-PLACE-DATABASE-CLOSE"))
        .order_side(OrderSide::Sell)
        .position_id(position_id)
        .last_px(Price::from("1.00010"))
        .liquidity_side(LiquiditySide::Maker)
        .commission(Money::from("2 USD"))
        .build();
    let mut expected = position;
    expected.apply(&closing_fill);

    let returned = cache
        .update_position_from_fill(position_id, &closing_fill)
        .unwrap();

    assert_eq!(
        serde_json::to_value(&returned).unwrap(),
        serde_json::to_value(expected.clone_without_events()).unwrap()
    );
    let cached = cache.position(&position_id).unwrap();
    assert_eq!(
        serde_json::to_value(&*cached).unwrap(),
        serde_json::to_value(&expected).unwrap(),
    );
    assert!(cached.is_closed());
    assert!(cache.is_position_closed(&position_id));
    assert!(!cache.is_position_open(&position_id));
}

#[rstest]
fn test_restore_position_snapshot_blob(mut cache: Cache) {
    let position = snapshot_test_position();
    let snapshot_ref = cache.snapshot_position_encoded(&position).unwrap();
    let mut restored = Cache::default();

    restored
        .restore_snapshot_blob(&snapshot_ref.blob_ref, snapshot_ref.blob.clone())
        .unwrap();
    restored
        .restore_snapshot_blob(&snapshot_ref.blob_ref, snapshot_ref.blob.clone())
        .unwrap();

    let frames = restored.position_snapshot_bytes(&position.id).unwrap();

    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].as_slice(), snapshot_ref.blob.as_ref());
    assert_eq!(
        restored
            .load_snapshot_blob(&snapshot_ref.blob_ref)
            .unwrap()
            .unwrap(),
        snapshot_ref.blob,
    );
    assert_eq!(
        restored.position_snapshots(Some(&position.id), None),
        cache.position_snapshots(Some(&position.id), None),
    );
    assert!(restored.position(&position.id).is_none());
    assert_eq!(
        restored.position_snapshot_parent_ids().collect::<Vec<_>>(),
        vec![&position.id]
    );
    assert_eq!(
        restored.position_snapshot_at_index(&position.id, 0),
        cache.position_snapshot_at_index(&position.id, 0),
    );
}

#[rstest]
fn test_restore_position_snapshot_blob_keeps_the_restored_bytes_verbatim() {
    let mut source_cache = Cache::default();
    let position = snapshot_test_position();
    let position_id = position.id;
    let snapshot_ref = source_cache.snapshot_position_encoded(&position).unwrap();
    let snapshot = source_cache
        .position_snapshots(Some(&position_id), None)
        .remove(0);
    // Same value, different bytes: anchors hash the frame, so re-encoding it would break them
    let pretty = Bytes::from(serde_json::to_vec_pretty(&snapshot).unwrap());
    let mut cache = Cache::default();

    cache
        .restore_snapshot_blob(&snapshot_ref.blob_ref, pretty.clone())
        .unwrap();

    assert_ne!(pretty, snapshot_ref.blob);
    assert_eq!(
        cache.position_snapshot_bytes(&position_id).unwrap(),
        vec![pretty.to_vec()],
    );
    assert_eq!(
        cache.position_snapshots(Some(&position_id), None),
        vec![snapshot],
    );
}

#[rstest]
fn test_restore_position_snapshot_blob_rejects_wrong_position(mut cache: Cache) {
    let mut position = snapshot_test_position();
    position.id = PositionId::new("OTHER-POSITION-1");
    let blob = Bytes::from(serde_json::to_vec(&position).unwrap());

    let err = cache
        .restore_snapshot_blob("cache://position-snapshots/P-1/0", blob)
        .unwrap_err();

    assert!(
        err.to_string().contains("does not match blob_ref position"),
        "err was: {err}",
    );
}

#[rstest]
fn test_restore_position_snapshot_blob_rejects_position_id_prefix_collision(mut cache: Cache) {
    let mut source_cache = Cache::default();
    let mut position = snapshot_test_position();
    position.id = PositionId::new("P-1-EXTRA");
    let snapshot_ref = source_cache.snapshot_position_encoded(&position).unwrap();

    let err = cache
        .restore_snapshot_blob("cache://position-snapshots/P-1/0", snapshot_ref.blob)
        .unwrap_err();

    assert!(
        err.to_string().contains("does not match blob_ref position"),
        "err was: {err}",
    );
}

#[rstest]
fn test_snapshot_position_failed_persist_keeps_frame_in_memory() {
    let mut cache = Cache::new(None, Some(Box::new(SnapshotBlobTestDatabase::fail_add())));
    let position = snapshot_test_position();

    cache.snapshot_position(&position).unwrap();

    assert_eq!(cache.position_snapshot_count(&position.id), 1);
    let restored: Position =
        serde_json::from_slice(&cache.position_snapshot_bytes(&position.id).unwrap()[0]).unwrap();
    let frames = cache.position_snapshots(Some(&position.id), None);
    assert_eq!(
        serde_json::to_value(&restored).unwrap(),
        serde_json::to_value(&frames[0]).unwrap()
    );
}

#[rstest]
fn test_load_snapshot_blob_loads_from_database_when_not_in_memory() {
    let mut source_cache = Cache::default();
    let position = snapshot_test_position();
    let snapshot_ref = source_cache.snapshot_position_encoded(&position).unwrap();

    let mut cache = Cache::new(
        None,
        Some(Box::new(SnapshotBlobTestDatabase::with_general(
            snapshot_ref.blob_ref.clone(),
            snapshot_ref.blob.clone(),
        ))),
    );

    let loaded = cache
        .load_snapshot_blob(&snapshot_ref.blob_ref)
        .expect("load snapshot blob");

    assert_eq!(loaded, Some(snapshot_ref.blob));
}

#[rstest]
#[case::unsupported_scheme(
    "file://position-snapshots/P-1/0",
    "unsupported cache snapshot blob_ref"
)]
#[case::missing_frame_separator(
    "cache://position-snapshots/P-1",
    "malformed position snapshot blob_ref"
)]
#[case::empty_position_id("cache://position-snapshots//0", "has empty position id")]
#[case::non_numeric_index(
    "cache://position-snapshots/P-1/not-a-number",
    "has invalid frame index"
)]
#[case::non_canonical_index("cache://position-snapshots/P-1/00", "has non-canonical frame index")]
fn test_restore_position_snapshot_blob_rejects_malformed_refs(
    #[case] blob_ref: &str,
    #[case] expected: &str,
) {
    let mut source_cache = Cache::default();
    let position = snapshot_test_position();
    let snapshot_ref = source_cache.snapshot_position_encoded(&position).unwrap();
    let mut cache = Cache::default();

    let err = cache
        .restore_snapshot_blob(blob_ref, snapshot_ref.blob)
        .expect_err("invalid blob_ref");

    assert!(err.to_string().contains(expected), "err was: {err}");
}

#[rstest]
fn test_restore_position_snapshot_blob_rejects_skipped_frame() {
    let mut source_cache = Cache::default();
    let position = snapshot_test_position();
    let snapshot_ref = source_cache.snapshot_position_encoded(&position).unwrap();
    let mut cache = Cache::default();

    let err = cache
        .restore_snapshot_blob("cache://position-snapshots/P-1/1", snapshot_ref.blob)
        .expect_err("skipped frame");

    assert!(
        err.to_string().contains("skips missing frame 0"),
        "err was: {err}",
    );
    assert_eq!(cache.position_snapshot_parent_ids().next(), None);
}

#[rstest]
fn test_restore_position_snapshot_blob_rejects_conflicting_frame_bytes() {
    let mut source_cache = Cache::default();
    let position = snapshot_test_position();
    let first_ref = source_cache.snapshot_position_encoded(&position).unwrap();
    let second_ref = source_cache.snapshot_position_encoded(&position).unwrap();
    let mut cache = Cache::default();

    cache
        .restore_snapshot_blob(&first_ref.blob_ref, first_ref.blob)
        .expect("restore first frame");
    let err = cache
        .restore_snapshot_blob(&first_ref.blob_ref, second_ref.blob)
        .expect_err("conflicting frame");

    assert!(
        err.to_string()
            .contains("already exists with different bytes"),
        "err was: {err}",
    );
}

#[rstest]
fn test_restore_position_snapshot_blob_rejects_invalid_json() {
    let mut cache = Cache::default();

    let err = cache
        .restore_snapshot_blob(
            "cache://position-snapshots/P-1/0",
            Bytes::from_static(b"not-json"),
        )
        .expect_err("invalid json");

    assert!(err.to_string().contains("expected"), "err was: {err}");
}

#[rstest]
#[case::native(Money::from("-10.00 USD"), None, true)]
#[case::fractional_native(Money::from_str_exact("0.015 USD").unwrap(), None, true)]
#[case::fractional_same_currency(Money::from_str_exact("0.015 USD").unwrap(), Some(Currency::USD()), true)]
#[case::conversion(Money::from("10.00 USD"), Some(Currency::EUR()), false)]
#[case::overflow(Money::from_raw(MONEY_RAW_MAX, Currency::USD()), None, false)]
fn test_position_realized_pnl_bound(
    mut cache: Cache,
    #[case] pnl: Money,
    #[case] currency: Option<Currency>,
    #[case] expected: bool,
) {
    let mut position = snapshot_test_position();
    let instrument_id = position.instrument_id;
    position.realized_pnl = Some(pnl);
    cache.add_position(&position, OmsType::Hedging).unwrap();
    position.id = PositionId::new("P-SECOND");
    cache.add_position(&position, OmsType::Hedging).unwrap();

    assert_eq!(
        cache.position_realized_pnl_is_bounded(&instrument_id, currency),
        expected,
    );
}

#[rstest]
fn test_position_realized_pnl_bound_rejects_possible_rounding_overflow(mut cache: Cache) {
    let mut position = snapshot_test_position();
    let currency = position.settlement_currency;
    #[allow(
        clippy::useless_conversion,
        reason = "Money raw width depends on precision mode"
    )]
    let raw_limit = MoneyRaw::try_from(Decimal::MAX.mantissa())
        .map_or(MONEY_RAW_MAX, |limit| MONEY_RAW_MAX.min(limit));
    position.realized_pnl = Some(Money::from_raw(raw_limit / 3, currency));
    for id in ["P-1", "P-2", "P-3"] {
        position.id = PositionId::new(id);
        cache
            .add_position_without_order(&position, OmsType::Hedging)
            .unwrap();
    }

    assert!(!cache.position_realized_pnl_is_bounded(&position.instrument_id, Some(currency)));
}

#[rstest]
#[case::append(|cache: &mut Cache, position: &Position| {
    cache.snapshot_position(position).unwrap();
})]
#[case::settle(|cache: &mut Cache, position: &Position| {
    cache.settle_position_snapshots(position, Some(Money::from("7.00 USD")));
})]
#[case::restore(|cache: &mut Cache, position: &Position| {
    let mut source = Cache::default();
    let snapshot = source.snapshot_position_encoded(position).unwrap();
    cache.restore_snapshot_blob(&snapshot.blob_ref, snapshot.blob).unwrap();
})]
fn test_position_realized_pnl_bound_is_invalidated_by_snapshots(
    mut cache: Cache,
    #[case] write_snapshot: fn(&mut Cache, &Position),
) {
    let position = snapshot_test_position();
    let instrument_id = position.instrument_id;
    cache.add_position(&position, OmsType::Hedging).unwrap();
    assert!(cache.position_realized_pnl_is_bounded(&instrument_id, None));

    write_snapshot(&mut cache, &position);

    assert!(!cache.position_realized_pnl_is_bounded(&instrument_id, None));
    cache.build_index();
    cache.update_position(&position).unwrap();
    assert!(!cache.position_realized_pnl_is_bounded(&instrument_id, None));
}

#[rstest]
#[case::native(Money::from("7.50 USD"), true)]
#[case::foreign(Money::from("7.50 EUR"), false)]
fn test_position_realized_pnl_bound_rebuilds_after_unrestricted_mutation(
    mut cache: Cache,
    #[case] edited_pnl: Money,
    #[case] expected: bool,
) {
    let prior = snapshot_test_position();
    let instrument_id = prior.instrument_id;
    cache.add_position(&prior, OmsType::Hedging).unwrap();
    let mut fresh = prior.clone();
    fresh.id = PositionId::new("P-FRESH");
    cache.add_position(&fresh, OmsType::Hedging).unwrap();

    cache.position_mut(&prior.id).unwrap().realized_pnl = Some(edited_pnl);
    assert!(!cache.position_realized_pnl_is_bounded(&instrument_id, None));

    cache.update_position(&fresh).unwrap();
    assert_eq!(
        cache.position_realized_pnl_is_bounded(&instrument_id, None),
        expected,
    );

    cache.reset();
    cache.add_position(&fresh, OmsType::Hedging).unwrap();
    assert!(cache.position_realized_pnl_is_bounded(&instrument_id, None));
}

#[rstest]
fn test_position_realized_pnl_bound_is_invalidated_when_snapshot_parent_is_added(mut cache: Cache) {
    let mut position = snapshot_test_position();
    let instrument_id = position.instrument_id;
    cache.add_position(&position, OmsType::Hedging).unwrap();
    position.id = PositionId::new("P-SNAPSHOT-PARENT");
    cache.snapshot_position(&position).unwrap();
    assert!(cache.position_realized_pnl_is_bounded(&instrument_id, None));

    cache.add_position(&position, OmsType::Hedging).unwrap();

    assert!(!cache.position_realized_pnl_is_bounded(&instrument_id, None));
}

#[rstest]
#[case::purge(true)]
#[case::settlement(false)]
fn test_position_realized_pnl_bound_rebuilds_after_snapshot_removal(
    mut cache: Cache,
    #[case] purge: bool,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let closed_id = closed_position_in_cache(&mut cache, &instrument, "P-ARCHIVED");
    let closed = cache.position_owned(&closed_id).unwrap();
    let position = snapshot_test_position();
    cache.add_position(&position, OmsType::Hedging).unwrap();
    cache.snapshot_position(&closed).unwrap();
    assert!(!cache.position_realized_pnl_is_bounded(&position.instrument_id, None));

    if purge {
        cache.purge_position(closed_id, false).unwrap();
    } else {
        cache.settle_position_snapshots(&closed, None);
    }

    cache.update_position(&position).unwrap();

    assert!(cache.position_realized_pnl_is_bounded(&position.instrument_id, None));
}

#[rstest]
#[case::overflow_with_two_positions(1)]
#[case::overflow_with_three_positions(2)]
fn test_position_realized_pnl_bound_refreshes_after_purging_largest_position(
    mut cache: Cache,
    #[case] divisor: MoneyRaw,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let closed_id = closed_position_in_cache(&mut cache, &instrument, "P-LARGEST");
    let mut closed = cache.position_owned(&closed_id).unwrap();
    let currency = closed.settlement_currency;
    let unit = (10 as MoneyRaw).pow(u32::from(FIXED_PRECISION - currency.precision));
    #[allow(
        clippy::useless_conversion,
        reason = "Money raw width depends on precision mode"
    )]
    let raw_limit = MoneyRaw::try_from(Decimal::MAX.mantissa())
        .map_or(MONEY_RAW_MAX, |limit| MONEY_RAW_MAX.min(limit));
    let outlier = (raw_limit / divisor / unit) * unit;
    closed.realized_pnl = Some(Money::from_raw(outlier, currency));
    cache.update_position(&closed).unwrap();
    let mut position = snapshot_test_position();
    position.realized_pnl = Some(Money::from("1.00 USD"));
    let instrument_id = position.instrument_id;
    cache.add_position(&position, OmsType::Hedging).unwrap();
    position.id = PositionId::new("P-SECOND");
    cache.add_position(&position, OmsType::Hedging).unwrap();
    assert!(!cache.position_realized_pnl_is_bounded(&instrument_id, None));

    cache.purge_position(closed_id, false).unwrap();
    position.id = PositionId::new("P-THIRD");
    cache.add_position(&position, OmsType::Hedging).unwrap();

    assert!(cache.position_realized_pnl_is_bounded(&instrument_id, None));
}

#[rstest]
#[case(0)]
#[case(1)]
#[case(3)]
fn test_position_snapshot_count(mut cache: Cache, #[case] n: usize) {
    let position = snapshot_test_position();
    let position_id = position.id;
    for _ in 0..n {
        cache.snapshot_position(&position).unwrap();
    }

    assert_eq!(cache.position_snapshot_count(&position_id), n);
}

#[rstest]
fn test_position_snapshot_count_unknown_position(cache: Cache) {
    assert_eq!(
        cache.position_snapshot_count(&PositionId::new("NOT-PRESENT")),
        0,
    );
}

#[rstest]
fn test_position_snapshot_revision_tracks_replacement_and_purge(mut cache: Cache) {
    let position = snapshot_test_position();
    let position_id = position.id;
    let mut other_position = snapshot_test_position();
    other_position.id = PositionId::from("P-REVISION-OTHER");

    cache.snapshot_position(&position).unwrap();
    cache.snapshot_position(&other_position).unwrap();

    assert_eq!(cache.position_snapshot_revision(&position_id), 0);
    assert_eq!(cache.position_snapshot_revision(&other_position.id), 0);

    cache.settle_position_snapshots(&position, Some(Money::from("7.00 USD")));

    assert_eq!(cache.position_snapshot_revision(&position_id), 1);
    assert_eq!(cache.position_snapshot_revision(&other_position.id), 0);
    assert_eq!(cache.position_snapshot_count(&position_id), 1);

    cache.purge_position(position_id, false).unwrap();

    assert_eq!(cache.position_snapshot_revision(&position_id), 2);
    assert_eq!(cache.position_snapshot_revision(&other_position.id), 0);
    assert_eq!(cache.position_snapshot_count(&position_id), 0);
    assert_eq!(cache.position_snapshot_count(&other_position.id), 1);
}

#[rstest]
fn test_position_snapshot_ids_filter_live_positions_by_instrument(mut cache: Cache) {
    let audusd_id = audusd_sim().id;
    let gbpusd_id = gbpusd_sim().id;
    let audusd_position = snapshot_test_position();
    let mut gbpusd_position = snapshot_test_position();
    gbpusd_position.id = PositionId::from("P-SNAPSHOT-GBPUSD");
    gbpusd_position.instrument_id = gbpusd_id;
    let mut stale_position = snapshot_test_position();
    stale_position.id = PositionId::from("P-SNAPSHOT-STALE");

    cache
        .add_position_without_order(&audusd_position, OmsType::Netting)
        .unwrap();
    cache
        .add_position_without_order(&gbpusd_position, OmsType::Hedging)
        .unwrap();
    cache.snapshot_position(&audusd_position).unwrap();
    cache.snapshot_position(&gbpusd_position).unwrap();
    cache.snapshot_position(&stale_position).unwrap();

    assert_eq!(
        cache.position_snapshot_ids(&audusd_id),
        AHashSet::from([audusd_position.id])
    );
    assert_eq!(
        cache.position_snapshot_ids(&gbpusd_id),
        AHashSet::from([gbpusd_position.id])
    );
}

#[rstest]
fn test_position_snapshots_from_preserves_order_and_skip(mut cache: Cache) {
    let position = snapshot_test_position();
    let position_id = position.id;
    for _ in 0..3 {
        cache.snapshot_position(&position).unwrap();
    }

    // skip=0 returns all three, in insertion order
    let all_from_zero = cache.position_snapshots_from(&position_id, 0);
    assert_eq!(all_from_zero.len(), 3);
    let all_ids: Vec<_> = all_from_zero.iter().map(|p| p.id).collect();

    let indexed_ids = (0..3)
        .map(|index| {
            cache
                .position_snapshot_at_index(&position_id, index)
                .unwrap()
                .id
        })
        .collect::<Vec<_>>();

    assert_eq!(indexed_ids, all_ids);
    assert!(cache.position_snapshot_at_index(&position_id, 3).is_none());

    // skip=1 returns the last two, matching the tail of the full list
    let from_one = cache.position_snapshots_from(&position_id, 1);
    let from_one_ids: Vec<_> = from_one.iter().map(|p| p.id).collect();
    assert_eq!(from_one_ids, all_ids[1..]);

    // skip at or past len returns empty
    assert!(cache.position_snapshots_from(&position_id, 3).is_empty());
    assert!(cache.position_snapshots_from(&position_id, 10).is_empty());

    // Unknown position returns empty regardless of skip
    assert!(
        cache
            .position_snapshots_from(&PositionId::new("NOT-PRESENT"), 0)
            .is_empty(),
    );
}

#[rstest]
fn test_position_snapshot_encodes_on_demand(mut cache: Cache) {
    let position = snapshot_test_position();
    let position_id = position.id;

    // With no database configured nothing forces the encode at snapshot time
    cache.snapshot_position(&position).unwrap();
    let blob_ref = position_snapshot_blob_ref(&position_id, 0);

    let unencoded = cache.get(&blob_ref).unwrap().cloned();
    let first = cache.position_snapshot_bytes(&position_id).unwrap();
    let second = cache.position_snapshot_bytes(&position_id).unwrap();
    let loaded = cache.load_snapshot_blob(&blob_ref).unwrap().unwrap();
    let snapshots = cache.position_snapshots(Some(&position_id), None);
    let from_zero = cache.position_snapshots_from(&position_id, 0);

    // No generic entry until a consumer asks, and repeat reads encode once
    assert_eq!(unencoded, None);
    assert_eq!(first.len(), 1);
    assert_eq!(first, second);
    assert_eq!(loaded.as_ref(), first[0].as_slice());
    assert_eq!(snapshots.len(), 1);
    assert_eq!(from_zero, snapshots);
    assert_eq!(
        serde_json::from_slice::<Position>(&first[0]).unwrap(),
        snapshots[0],
    );
}

#[rstest]
fn test_position_snapshot_persists_eagerly_with_database() {
    let mut cache = Cache::new(None, Some(Box::new(SnapshotBlobTestDatabase::default())));
    let position = snapshot_test_position();
    let position_id = position.id;

    cache.snapshot_position(&position).unwrap();
    let blob_ref = position_snapshot_blob_ref(&position_id, 0);

    let persisted = cache.get(&blob_ref).unwrap().cloned().unwrap();
    let frames = cache.position_snapshot_bytes(&position_id).unwrap();

    // A backing database has to receive the frame now, so the encode cannot be deferred
    assert_eq!(persisted.as_ref(), frames[0].as_slice());
    assert_eq!(
        serde_json::from_slice::<Position>(&persisted).unwrap(),
        cache.position_snapshots(Some(&position_id), None)[0],
    );
}

#[rstest]
fn test_snapshot_position_encoded_returns_the_stored_frame_bytes(mut cache: Cache) {
    let position = snapshot_test_position();
    let position_id = position.id;

    let snapshot_ref = cache.snapshot_position_encoded(&position).unwrap();
    let frames = cache.position_snapshot_bytes(&position_id).unwrap();

    assert_eq!(
        snapshot_ref.blob_ref,
        position_snapshot_blob_ref(&position_id, 0),
    );
    assert_eq!(frames.len(), 1);
    assert_eq!(snapshot_ref.blob.as_ref(), frames[0].as_slice());
    assert_eq!(
        cache.get(&snapshot_ref.blob_ref).unwrap().cloned(),
        Some(snapshot_ref.blob),
    );
}

#[rstest]
fn test_restore_snapshot_blob_is_idempotent_for_own_frame_bytes(mut cache: Cache) {
    let position = snapshot_test_position();
    let position_id = position.id;

    cache.snapshot_position(&position).unwrap();
    let blob_ref = position_snapshot_blob_ref(&position_id, 0);
    let blob = cache.load_snapshot_blob(&blob_ref).unwrap().unwrap();

    cache
        .restore_snapshot_blob(&blob_ref, blob.clone())
        .unwrap();

    assert_eq!(cache.position_snapshot_count(&position_id), 1);
    assert_eq!(
        cache.position_snapshot_bytes(&position_id).unwrap(),
        vec![blob.to_vec()],
    );
}

#[rstest]
fn test_restore_snapshot_blob_rejects_conflicting_bytes_for_unencoded_frame(mut cache: Cache) {
    let position = snapshot_test_position();
    let position_id = position.id;
    let mut source_cache = Cache::default();
    let other_ref = source_cache.snapshot_position_encoded(&position).unwrap();

    // Frame stored without encoding, so the conflicting-bytes check has to encode it before
    // it can reject the other cache's frame, whose snapshot ID carries a different UUID.
    cache.snapshot_position(&position).unwrap();
    let blob_ref = position_snapshot_blob_ref(&position_id, 0);

    let err = cache
        .restore_snapshot_blob(&blob_ref, other_ref.blob.clone())
        .expect_err("conflicting frame");
    let stored = cache.load_snapshot_blob(&blob_ref).unwrap().unwrap();

    assert_ne!(other_ref.blob, stored);
    assert!(
        err.to_string()
            .contains("already exists with different bytes"),
        "err was: {err}",
    );
    assert_eq!(
        cache.position_snapshot_bytes(&position_id).unwrap(),
        vec![stored.to_vec()],
    );
}

#[rstest]
fn test_settle_position_snapshots_replaces_frames_and_keeps_durable_blobs(mut cache: Cache) {
    let position = snapshot_test_position();
    let position_id = position.id;
    let mut other_position = snapshot_test_position();
    other_position.id = PositionId::new("P-2");
    let first_ref = cache.snapshot_position_encoded(&position).unwrap();
    let second_ref = cache.snapshot_position_encoded(&position).unwrap();
    cache.snapshot_position_encoded(&other_position).unwrap();

    cache.settle_position_snapshots(&position, Some(Money::from("7.00 USD")));

    let settled = cache.position_snapshots(Some(&position_id), None);

    // The two stale frames become one worth the settled total
    assert_eq!(cache.position_snapshot_count(&position_id), 1);
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].realized_pnl, Some(Money::from("7.00 USD")));
    // The settled frame holds none of the current cycle's fills but keeps the trades known
    // under the ID.
    assert!(settled[0].events.is_empty());
    assert_eq!(settled[0].trade_ids, position.trade_ids);
    assert_eq!(cache.position_snapshot_count(&other_position.id), 1);
    // Durable blobs are untouched, matching `purge_position`, so an anchor still resolves
    assert_eq!(
        cache.load_snapshot_blob(&first_ref.blob_ref).unwrap(),
        Some(first_ref.blob),
    );
    assert_eq!(
        cache.load_snapshot_blob(&second_ref.blob_ref).unwrap(),
        Some(second_ref.blob),
    );
}

#[rstest]
#[case::closed_cycle(Some(Money::from("7.00 USD")), true)]
#[case::closed_cycle_without_frame(Some(Money::from("7.00 USD")), false)]
#[case::no_closed_cycle(None, true)]
fn test_settle_position_snapshots_keeps_cycles_outside_replay(
    #[case] closed_cycles_pnl: Option<Money>,
    #[case] archive_replayed: bool,
) {
    let earlier = snapshot_test_position();
    let position_id = earlier.id;
    let (refs, database) = persisted_position_snapshots(&earlier, 2);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    futures::executor::block_on(cache.reload()).unwrap();
    // A base currency commission adds an adjustment that the replay log does not hold
    let mut fill = snapshot_test_position().events[0].clone();
    fill.commission = Some(Money::from("1.00 AUD"));
    let position = Position::new(&InstrumentAny::CurrencyPair(audusd_sim()), fill);
    if archive_replayed {
        cache.snapshot_position(&position).unwrap();
    }

    for _ in 0..2 {
        cache.settle_position_snapshots(&position, closed_cycles_pnl);
    }

    let settled: Vec<_> = cache
        .position_snapshots(Some(&position_id), None)
        .into_iter()
        .skip(refs.len())
        .map(|snapshot| snapshot.realized_pnl)
        .collect();
    let next = cache.snapshot_position_encoded(&position).unwrap();

    assert_eq!(
        cache.position_snapshot_bytes(&position_id).unwrap()[..2],
        [refs[0].blob.to_vec(), refs[1].blob.to_vec()]
    );
    assert_eq!(position.adjustments.len(), 1);
    assert_eq!(settled, Vec::from_iter(closed_cycles_pnl.map(Some)));
    assert_eq!(next.blob_ref, position_snapshot_blob_ref(&position_id, 3));
}

#[rstest]
#[case::next_cycle(false, 1, 0)]
#[case::voided_close(true, 0, 1)]
fn test_update_position_removes_archived_cycle_only_when_voided(
    mut cache: Cache,
    #[case] voided: bool,
    #[case] expected_count: usize,
    #[case] expected_revision: u64,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let position_id = closed_position_in_cache(&mut cache, &instrument, "P-1");
    let mut position = cache.position_owned(&position_id).unwrap();
    cache.snapshot_position(&position).unwrap();

    if voided {
        let close = position.events[1].clone();
        let correction = reversal_fill_void(&close, close.last_qty);
        position
            .apply_fill_void(correction, close.last_qty, None)
            .unwrap();
    } else {
        position = snapshot_test_position();
    }

    cache.update_position(&position).unwrap();

    assert!(position.is_open());
    assert_eq!(cache.position_snapshot_count(&position_id), expected_count);
    assert_eq!(
        cache.position_snapshot_revision(&position_id),
        expected_revision
    );
}

#[rstest]
fn test_restore_snapshot_blob_after_settling_to_nothing_requires_the_first_frame(mut cache: Cache) {
    let position = snapshot_test_position();
    let position_id = position.id;
    let first_ref = cache.snapshot_position_encoded(&position).unwrap();
    let second_ref = cache.snapshot_position_encoded(&position).unwrap();

    cache.settle_position_snapshots(&position, None);

    // Settling to nothing empties the frame vector, so the contiguous-index rule rejects a
    // later frame instead of leaving a hole, and accepts frame 0.
    let err = cache
        .restore_snapshot_blob(&second_ref.blob_ref, second_ref.blob.clone())
        .expect_err("skipped frame");
    cache
        .restore_snapshot_blob(&first_ref.blob_ref, first_ref.blob.clone())
        .unwrap();

    assert!(
        err.to_string().contains("skips missing frame 0"),
        "err was: {err}",
    );
    assert_eq!(cache.position_snapshot_count(&position_id), 1);
    assert_eq!(
        cache.position_snapshot_bytes(&position_id).unwrap(),
        vec![first_ref.blob.to_vec()],
    );
}

#[rstest]
fn test_cache_load_restores_position_snapshots(
    #[values(CacheLoad::Reload, CacheLoad::All, CacheLoad::Positions)] load: CacheLoad,
    #[values(1, 2)] loads: usize,
) {
    let position = snapshot_test_position();
    let position_id = position.id;
    let (refs, database) = persisted_position_snapshots(&position, 11);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    for _ in 0..loads {
        load.run(&mut cache);
    }

    let restored = cache.position_snapshot_bytes(&position_id).unwrap();
    let next = cache.snapshot_position_encoded(&position).unwrap();

    let expected: Vec<_> = refs.iter().map(|frame| frame.blob.to_vec()).collect();
    assert_eq!(restored, expected);
    assert_eq!(
        next.blob_ref,
        position_snapshot_blob_ref(&position_id, refs.len())
    );
    assert_eq!(cache.position_snapshot_count(&position_id), refs.len() + 1);
    assert_eq!(cache.position_snapshot_revision(&position_id), loads as u64);

    for frame in &refs {
        assert_eq!(cache.get(&frame.blob_ref).unwrap(), Some(&frame.blob));
    }
}

#[rstest]
#[case::missing(None)]
#[case::unreadable(Some(Bytes::from_static(b"INVALID")))]
fn test_reload_with_damaged_position_snapshot_keeps_remaining_frames(
    #[case] damaged: Option<Bytes>,
    #[values(0, 1)] index: usize,
) {
    let position = snapshot_test_position();
    let position_id = position.id;
    let (mut refs, mut database) = persisted_position_snapshots(&position, 3);
    let damaged_ref = refs.remove(index).blob_ref;
    match &damaged {
        Some(blob) => database.general.insert(damaged_ref.clone(), blob.clone()),
        None => database.general.remove(&damaged_ref),
    };

    let mut cache = Cache::new(None, Some(Box::new(database)));

    futures::executor::block_on(cache.reload()).unwrap();

    for frame in &refs {
        cache
            .restore_snapshot_blob(&frame.blob_ref, frame.blob.clone())
            .unwrap();
    }

    let restored = cache.position_snapshot_bytes(&position_id).unwrap();
    let next = cache.snapshot_position_encoded(&position).unwrap();

    let expected: Vec<_> = refs.iter().map(|frame| frame.blob.to_vec()).collect();
    assert_eq!(restored, expected);
    assert_eq!(next.blob_ref, position_snapshot_blob_ref(&position_id, 3));
    assert_eq!(cache.get(&damaged_ref).unwrap(), damaged.as_ref());

    for frame in &refs {
        assert_eq!(cache.get(&frame.blob_ref).unwrap(), Some(&frame.blob));
    }
}

#[rstest]
#[case::restored(false)]
#[case::settled(true)]
fn test_position_snapshot_after_archive_gap_follows_last_index(#[case] settle: bool) {
    let position = snapshot_test_position();
    let position_id = position.id;
    let (refs, mut database) = persisted_position_snapshots(&position, 4);
    for frame in &refs[1..3] {
        database.general.remove(&frame.blob_ref);
    }

    let mut cache = Cache::new(None, Some(Box::new(database)));
    futures::executor::block_on(cache.reload()).unwrap();

    if settle {
        cache.settle_position_snapshots(&position, Some(Money::from("7.00 USD")));
    }

    let next = cache.snapshot_position_encoded(&position).unwrap();

    assert_eq!(next.blob_ref, position_snapshot_blob_ref(&position_id, 4));
    assert_eq!(
        cache.position_snapshot_bytes(&position_id).unwrap().last(),
        Some(&next.blob.to_vec())
    );
}

#[rstest]
fn test_snapshot_blob_references_after_archive_gap_keep_persisted_index() {
    let position = snapshot_test_position();
    let (refs, mut database) = persisted_position_snapshots(&position, 3);
    database.general.remove(&refs[0].blob_ref);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    futures::executor::block_on(cache.reload()).unwrap();

    let missing = cache.load_snapshot_blob(&refs[0].blob_ref).unwrap();
    let conflict = cache
        .restore_snapshot_blob(&refs[1].blob_ref, refs[2].blob.clone())
        .unwrap_err();

    assert_eq!(missing, None);
    assert_eq!(
        conflict.to_string(),
        "position snapshot frame 1 for P-1 already exists with different bytes"
    );
    assert_eq!(cache.get(&refs[1].blob_ref).unwrap(), Some(&refs[1].blob));
}

#[rstest]
fn test_cache_load_removes_position_snapshots_missing_from_database(
    #[values(CacheLoad::Reload, CacheLoad::All, CacheLoad::Positions)] load: CacheLoad,
) {
    let position = snapshot_test_position();
    let position_id = position.id;
    let (refs, mut database) = persisted_position_snapshots(&position, 1);
    database.general.remove(&refs[0].blob_ref);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    cache
        .restore_snapshot_blob(&refs[0].blob_ref, refs[0].blob.clone())
        .unwrap();

    load.run(&mut cache);

    assert_eq!(cache.position_snapshot_bytes(&position_id), None);
    assert_eq!(cache.get(&refs[0].blob_ref).unwrap(), None);
    assert_eq!(cache.position_snapshot_revision(&position_id), 1);
}

#[rstest]
fn test_reload_logs_damaged_position_snapshots() {
    const CHILD: &str = "NAUTILUS_TEST_POSITION_SNAPSHOT_LOG_CHILD";

    // The crate's logging tests also use the process-wide logger
    if std::env::var(CHILD).as_deref() != Ok("1") {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cache::tests::test_reload_logs_damaged_position_snapshots",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let diagnostics = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{diagnostics}");
        assert_eq!(
            diagnostics.lines().collect::<Vec<_>>(),
            [
                "Cannot restore position snapshot: position snapshot blob_ref \
                cache://position-snapshots/P-1/INVALID has invalid frame index: \
                invalid digit found in string",
                "Cannot restore position snapshot 1 for P-1: expected value at line 1 column 1",
                "Restored 2 of 3 position snapshots for P-1, \
                historical realized PnL is incomplete",
            ]
        );
        return;
    }

    let position = snapshot_test_position();
    let (refs, mut database) = persisted_position_snapshots(&position, 3);
    let invalid = Bytes::from_static(b"INVALID");
    database
        .general
        .insert(refs[1].blob_ref.clone(), invalid.clone());
    database.general.insert(
        "cache://position-snapshots/P-1/INVALID".to_string(),
        invalid,
    );
    let mut cache = Cache::new(None, Some(Box::new(database)));
    log::set_logger(&ErrorLog).unwrap();
    log::set_max_level(log::LevelFilter::Error);

    futures::executor::block_on(cache.reload()).unwrap();
}

struct ErrorLog;

impl log::Log for ErrorLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() == log::Level::Error
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("{}", record.args());
        }
    }

    fn flush(&self) {}
}

#[rstest]
#[case::filled(None)]
#[case::fee_only(Some(false))]
#[case::funding_only(Some(true))]
fn test_snapshot_position_after_reload_skips_archived_cycle(#[case] voided_fee: Option<bool>) {
    let closed_position = || {
        if let Some(voided_fee) = voided_fee {
            let mut position = snapshot_test_position();
            let fill = position.events[0].clone();
            let funding = funding_adjustment(&position, "-1.00 USD");
            position.apply_adjustment(funding).unwrap();
            let commission_voided = fill.commission.filter(|_| voided_fee);
            let correction = reversal_fill_void(&fill, fill.last_qty);
            position
                .apply_fill_void(correction, fill.last_qty, commission_voided)
                .unwrap();
            position
        } else {
            let mut cache = Cache::default();
            let instrument = InstrumentAny::CurrencyPair(audusd_sim());
            let position_id = closed_position_in_cache(&mut cache, &instrument, "P-1");
            cache.position_owned(&position_id).unwrap()
        }
    };

    let position = closed_position();
    let next_cycle = closed_position();
    let (refs, database) = persisted_position_snapshots(&position, 1);
    let calls = Arc::clone(&database.database_calls);
    let mut cache = Cache::new(None, Some(Box::new(database)));
    futures::executor::block_on(cache.reload()).unwrap();
    let reloaded = cache.position_owned(&position.id).unwrap();

    cache.snapshot_position(&reloaded).unwrap();
    let repeated = cache.snapshot_position_encoded(&reloaded).unwrap();
    let count_repeated = cache.position_snapshot_count(&position.id);
    let writes_repeated = calls.lock().metadata_writes.clone();
    cache.snapshot_position(&next_cycle).unwrap();

    assert_eq!(position.events.is_empty(), voided_fee.is_some());
    assert_eq!(
        position.fee_only_fill_id().is_some(),
        voided_fee == Some(false)
    );
    assert_eq!(repeated, refs[0]);
    assert_eq!(count_repeated, 1);
    assert_eq!(writes_repeated, ["add", "add"]);
    assert_eq!(next_cycle.realized_pnl, position.realized_pnl);
    assert_eq!(cache.position_snapshot_count(&position.id), 2);
}

#[rstest]
fn test_reload_with_only_unreadable_position_snapshot_restores_no_frames() {
    let position = snapshot_test_position();
    let position_id = position.id;
    let (refs, mut database) = persisted_position_snapshots(&position, 1);
    let mut other_position = snapshot_test_position();
    other_position.id = PositionId::new("P-2");
    let other = Cache::default()
        .snapshot_position_encoded(&other_position)
        .unwrap();
    database
        .general
        .insert(refs[0].blob_ref.clone(), other.blob.clone());
    database
        .general
        .insert("cache://position-snapshots/ /0".to_string(), other.blob);
    let mut cache = Cache::new(None, Some(Box::new(database)));

    futures::executor::block_on(cache.reload()).unwrap();
    cache.build_index();

    assert!(cache.position_exists(&position_id));
    assert_eq!(cache.position_snapshot_bytes(&position_id), None);
}

#[rstest]
fn test_reload_skips_position_snapshots_without_a_cached_position() {
    let position = snapshot_test_position();
    let position_id = position.id;
    let (refs, mut database) = persisted_position_snapshots(&position, 1);
    database.positions.clear();
    let mut cache = Cache::new(None, Some(Box::new(database)));

    futures::executor::block_on(cache.reload()).unwrap();

    assert_eq!(cache.position_snapshot_bytes(&position_id), None);
    assert_eq!(
        cache.load_snapshot_blob(&refs[0].blob_ref).unwrap(),
        Some(refs[0].blob.clone())
    );
}

#[rstest]
#[case::settled(false)]
#[case::purged(true)]
fn test_position_snapshot_after_removal_preserves_earlier_blobs(
    mut cache: Cache,
    #[case] purge: bool,
) {
    let position = snapshot_test_position();
    let position_id = position.id;
    let first = cache.snapshot_position_encoded(&position).unwrap();
    let second = cache.snapshot_position_encoded(&position).unwrap();

    if purge {
        cache.purge_position(position_id, false).unwrap();
    } else {
        cache.settle_position_snapshots(&position, Some(Money::from("7.00 USD")));
    }

    let next = cache.snapshot_position_encoded(&position).unwrap();

    assert_eq!(next.blob_ref, position_snapshot_blob_ref(&position_id, 2));
    assert_eq!(cache.get(&first.blob_ref).unwrap(), Some(&first.blob));
    assert_eq!(cache.get(&second.blob_ref).unwrap(), Some(&second.blob));
}

#[derive(Clone, Copy, Debug)]
enum CacheLoad {
    Reload,
    All,
    Positions,
}

impl CacheLoad {
    fn run(self, cache: &mut Cache) {
        futures::executor::block_on(async {
            match self {
                Self::Reload => cache.reload().await,
                Self::All => cache.cache_all().await,
                Self::Positions => cache.cache_positions().await,
            }
        })
        .unwrap();
    }
}

fn persisted_position_snapshots(
    position: &Position,
    count: usize,
) -> (Vec<CacheSnapshotRef>, SnapshotBlobTestDatabase) {
    let mut source = Cache::default();
    let refs: Vec<_> = (0..count)
        .map(|_| source.snapshot_position_encoded(position).unwrap())
        .collect();
    let mut database =
        SnapshotBlobTestDatabase::with_position_oms(position.clone(), OmsType::Netting);
    database.general.extend(
        refs.iter()
            .map(|frame| (frame.blob_ref.clone(), frame.blob.clone())),
    );

    (refs, database)
}

fn position_snapshot_blob_ref(position_id: &PositionId, index: usize) -> String {
    format!(
        "cache://position-snapshots/{}/{index}",
        position_id.as_str()
    )
}

#[rstest]
fn test_add_trades_same_timestamp_adds_all(mut cache: Cache) {
    // multiple trades at same timestamp (e.g., large order sweeping levels)
    let ts = UnixNanos::from(1000);
    let instrument_id = InstrumentId::from("AUDUSD.SIM");

    let trade1 = TradeTick::new(
        instrument_id,
        Price::from("1.00000"),
        Quantity::from(100_000),
        AggressorSide::Buy,
        TradeId::new("1"),
        ts,
        ts,
    );

    let trade2 = TradeTick::new(
        instrument_id,
        Price::from("1.00001"),
        Quantity::from(100_000),
        AggressorSide::Buy,
        TradeId::new("2"),
        ts,
        ts,
    );

    let trade3 = TradeTick::new(
        instrument_id,
        Price::from("1.00002"),
        Quantity::from(100_000),
        AggressorSide::Buy,
        TradeId::new("3"),
        ts,
        ts,
    );

    cache.add_trade(trade1).unwrap();
    cache.add_trades(&[trade2, trade3]).unwrap();

    // all three trades should be in cache
    let result = cache.trades(&instrument_id).unwrap();
    assert_eq!(
        result.len(),
        3,
        "All trades with same timestamp should be added"
    );
}

#[rstest]
fn test_add_quotes_same_timestamp_adds_all(mut cache: Cache) {
    // multiple quotes at same timestamp
    let ts = UnixNanos::from(1000);
    let instrument_id = InstrumentId::from("AUDUSD.SIM");

    let quote1 = QuoteTick::new(
        instrument_id,
        Price::from("1.00000"),
        Price::from("1.00001"),
        Quantity::from(100_000),
        Quantity::from(100_000),
        ts,
        ts,
    );

    let quote2 = QuoteTick::new(
        instrument_id,
        Price::from("1.00002"),
        Price::from("1.00003"),
        Quantity::from(100_000),
        Quantity::from(100_000),
        ts,
        ts,
    );

    let quote3 = QuoteTick::new(
        instrument_id,
        Price::from("1.00004"),
        Price::from("1.00005"),
        Quantity::from(100_000),
        Quantity::from(100_000),
        ts,
        ts,
    );

    cache.add_quote(quote1).unwrap();
    cache.add_quotes(&[quote2, quote3]).unwrap();

    // all three quotes should be in cache
    let result = cache.quotes(&instrument_id).unwrap();
    assert_eq!(
        result.len(),
        3,
        "All quotes with same timestamp should be added"
    );
}

#[rstest]
fn test_add_time_bars_same_timestamp_replaces_front(mut cache: Cache) {
    // for time bars, a bar with the same ts_event replaces the cached bar
    let ts = UnixNanos::from(1000);
    let bar_type = BarType::from("AUDUSD.SIM-1-MINUTE-BID-EXTERNAL");

    let bar1 = Bar::new(
        bar_type,
        Price::from("1.00000"),
        Price::from("1.00001"),
        Price::from("0.99999"),
        Price::from("1.00000"),
        Quantity::from(100_000),
        ts,
        ts,
    );

    let bar2 = Bar::new(
        bar_type,
        Price::from("1.00001"),
        Price::from("1.00002"),
        Price::from("1.00000"),
        Price::from("1.00001"),
        Quantity::from(100_000),
        ts,
        ts,
    );

    let bar3 = Bar::new(
        bar_type,
        Price::from("1.00002"),
        Price::from("1.00003"),
        Price::from("1.00001"),
        Price::from("1.00002"),
        Quantity::from(100_000),
        ts,
        ts,
    );

    cache.add_bar(bar1).unwrap();
    cache.add_bars(&[bar2, bar3]).unwrap();

    // one bar remains; the last bar added at the same timestamp wins
    let result = cache.bars(&bar_type).unwrap();
    assert_eq!(
        result.len(),
        1,
        "Bars with same ts_event should not accumulate"
    );
    assert_eq!(result[0].close, Price::from("1.00002"));
}

#[rstest]
fn test_add_renko_bars_same_timestamp_adds_all(mut cache: Cache) {
    // mirrors `test_renko_bar_aggregator_multiple_bricks_in_one_update`: a 25-pip
    // move with a 10-pip brick size emits two distinct bricks stamped with the
    // update's ts
    let ts = UnixNanos::from(1000);
    let bar_type = BarType::from("AUDUSD.SIM-10-RENKO-MID-INTERNAL");

    let brick1 = Bar::new(
        bar_type,
        Price::from("1.00000"),
        Price::from("1.00010"),
        Price::from("1.00000"),
        Price::from("1.00010"),
        Quantity::from(1),
        ts,
        ts,
    );

    let brick2 = Bar::new(
        bar_type,
        Price::from("1.00010"),
        Price::from("1.00020"),
        Price::from("1.00010"),
        Price::from("1.00020"),
        Quantity::from(1),
        ts,
        ts,
    );

    // a subsequent update at a later ts emits a further brick
    let brick3 = Bar::new(
        bar_type,
        Price::from("1.00020"),
        Price::from("1.00030"),
        Price::from("1.00020"),
        Price::from("1.00030"),
        Quantity::from(1),
        UnixNanos::from(2000),
        UnixNanos::from(2000),
    );

    cache.add_bar(brick1).unwrap();
    cache.add_bar(brick2).unwrap();
    cache.add_bar(brick3).unwrap();

    // all distinct bricks are cached, newest first
    let result = cache.bars(&bar_type).unwrap();
    assert_eq!(
        result.len(),
        3,
        "Distinct Renko bricks with the same ts_event should be added"
    );
    let stamps: Vec<_> = result.iter().map(|b| b.ts_event).collect();
    assert_eq!(
        stamps,
        vec![
            UnixNanos::from(2000),
            UnixNanos::from(1000),
            UnixNanos::from(1000),
        ]
    );
    assert_eq!(result[1].open, Price::from("1.00010"));
    assert_eq!(result[2].open, Price::from("1.00000"));
}

#[rstest]
fn test_add_volume_bars_same_timestamp_adds_all(mut cache: Cache) {
    // mirrors `test_volume_bar_aggregator_builds_multiple_bars_from_large_update`:
    // a single 25-lot trade with a 10-lot threshold emits two bars stamped with the
    // trade's ts, identical in content for a single-price trade
    let ts = UnixNanos::from(1000);
    let bar_type = BarType::from("AUDUSD.SIM-10-VOLUME-LAST-INTERNAL");

    let bar1 = Bar::new(
        bar_type,
        Price::from("1.00001"),
        Price::from("1.00001"),
        Price::from("1.00001"),
        Price::from("1.00001"),
        Quantity::from(10),
        ts,
        ts,
    );

    let bar2 = Bar::new(
        bar_type,
        Price::from("1.00001"),
        Price::from("1.00001"),
        Price::from("1.00001"),
        Price::from("1.00001"),
        Quantity::from(10),
        ts,
        ts,
    );

    cache.add_bars(&[bar1, bar2]).unwrap();

    // both bars are cached despite sharing ts_event and content
    let result = cache.bars(&bar_type).unwrap();
    assert_eq!(
        result.len(),
        2,
        "Distinct volume bars with the same ts_event should be added"
    );
    assert_eq!(result[0].volume, Quantity::from(10));
    assert_eq!(result[1].volume, Quantity::from(10));
}

#[rstest]
fn test_add_bar_historical_older_than_front_inserted_behind(mut cache: Cache) {
    let bar_type = BarType::from("AUDUSD.SIM-1-MINUTE-BID-EXTERNAL");

    cache
        .add_bar(bar(bar_type, UnixNanos::from(2_000), "1.00002"))
        .unwrap();
    cache
        .add_bar_historical(bar(bar_type, UnixNanos::from(1_000), "1.00001"))
        .unwrap();

    let result = cache.bars(&bar_type).unwrap();
    let stamps: Vec<_> = result.iter().map(|b| b.ts_event).collect();
    assert_eq!(stamps, vec![UnixNanos::from(2_000), UnixNanos::from(1_000)]);
}

#[rstest]
fn test_add_bar_historical_equal_ts_event_time_bar_replaces_at_position(mut cache: Cache) {
    let bar_type = BarType::from("AUDUSD.SIM-1-MINUTE-BID-EXTERNAL");

    cache
        .add_bars(&[
            bar(bar_type, UnixNanos::from(1_000), "1.00001"),
            bar(bar_type, UnixNanos::from(2_000), "1.00002"),
            bar(bar_type, UnixNanos::from(3_000), "1.00003"),
        ])
        .unwrap();

    cache
        .add_bar_historical(bar(bar_type, UnixNanos::from(2_000), "1.00009"))
        .unwrap();

    let result = cache.bars(&bar_type).unwrap();
    assert_eq!(result.len(), 3);
    let stamps: Vec<_> = result.iter().map(|b| b.ts_event).collect();
    assert_eq!(
        stamps,
        vec![
            UnixNanos::from(3_000),
            UnixNanos::from(2_000),
            UnixNanos::from(1_000),
        ]
    );
    assert_eq!(result[1].close, Price::from("1.00009"));
    assert_eq!(result[0].close, Price::from("1.00003"));
    assert_eq!(result[2].close, Price::from("1.00001"));
}

#[rstest]
fn test_add_bar_historical_equal_ts_event_non_time_bar_inserted(mut cache: Cache) {
    let ts = UnixNanos::from(1000);
    let bar_type = BarType::from("AUDUSD.SIM-10-RENKO-MID-INTERNAL");

    let brick1 = Bar::new(
        bar_type,
        Price::from("1.00000"),
        Price::from("1.00010"),
        Price::from("1.00000"),
        Price::from("1.00010"),
        Quantity::from(1),
        ts,
        ts,
    );

    let brick2 = Bar::new(
        bar_type,
        Price::from("1.00010"),
        Price::from("1.00020"),
        Price::from("1.00010"),
        Price::from("1.00020"),
        Quantity::from(1),
        ts,
        ts,
    );

    cache.add_bar(brick1).unwrap();
    cache.add_bar_historical(brick2).unwrap();

    let result = cache.bars(&bar_type).unwrap();
    assert_eq!(result.len(), 2);
}

#[rstest]
fn test_add_bar_historical_at_capacity_evicts_oldest() {
    let mut cache = cache_with_data_capacity(1_000, 2);
    let bar_type = BarType::from("AUDUSD.SIM-1-MINUTE-BID-EXTERNAL");

    cache
        .add_bars(&[
            bar(bar_type, UnixNanos::from(1_000), "1.00001"),
            bar(bar_type, UnixNanos::from(3_000), "1.00003"),
        ])
        .unwrap();
    cache
        .add_bar_historical(bar(bar_type, UnixNanos::from(2_000), "1.00002"))
        .unwrap();

    let result = cache.bars(&bar_type).unwrap();
    let stamps: Vec<_> = result.iter().map(|b| b.ts_event).collect();
    assert_eq!(stamps, vec![UnixNanos::from(3_000), UnixNanos::from(2_000)]);
}

#[rstest]
fn test_add_bar_newer_ts_event_pushes(mut cache: Cache) {
    let bar_type = BarType::from("AUDUSD.SIM-1-MINUTE-BID-EXTERNAL");

    cache
        .add_bar(bar(bar_type, UnixNanos::from(1_000), "1.00000"))
        .unwrap();
    cache
        .add_bar(bar(bar_type, UnixNanos::from(61_000), "1.00001"))
        .unwrap();

    let result = cache.bars(&bar_type).unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].ts_event, UnixNanos::from(61_000)); // newest first
    assert_eq!(result[1].ts_event, UnixNanos::from(1_000));
}

#[rstest]
fn test_add_bar_older_ts_event_skipped(mut cache: Cache) {
    let bar_type = BarType::from("AUDUSD.SIM-1-MINUTE-BID-EXTERNAL");

    cache
        .add_bar(bar(bar_type, UnixNanos::from(61_000), "1.00001"))
        .unwrap();
    cache
        .add_bar(bar(bar_type, UnixNanos::from(1_000), "1.00000"))
        .unwrap();

    // the older bar is not added and the front bar is unchanged
    let result = cache.bars(&bar_type).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].ts_event, UnixNanos::from(61_000));
    assert_eq!(result[0].close, Price::from("1.00001"));
}

#[rstest]
fn test_add_bars_older_history_after_newer_bars_skipped(mut cache: Cache) {
    // an overlapping historical request for older history after newer bars are cached
    let bar_type = BarType::from("AUDUSD.SIM-1-MINUTE-BID-EXTERNAL");

    // newest window already cached
    cache
        .add_bars(&[
            bar(bar_type, UnixNanos::from(121_000), "1.00002"),
            bar(bar_type, UnixNanos::from(181_000), "1.00003"),
        ])
        .unwrap();

    // older overlapping request: only the bar matching the front ts_event replaces it,
    // everything older than the front is skipped
    cache
        .add_bars(&[
            bar(bar_type, UnixNanos::from(1_000), "0.99998"),
            bar(bar_type, UnixNanos::from(61_000), "0.99999"),
            bar(bar_type, UnixNanos::from(121_000), "1.00005"),
            bar(bar_type, UnixNanos::from(181_000), "1.00006"),
        ])
        .unwrap();

    let result = cache.bars(&bar_type).unwrap();
    assert_eq!(result.len(), 2);
    let stamps: Vec<_> = result.iter().map(|b| b.ts_event).collect();
    assert_eq!(
        stamps,
        vec![UnixNanos::from(181_000), UnixNanos::from(121_000)]
    );
    // the front bar was replaced by the later data; the older cached bar is unchanged
    assert_eq!(result[0].close, Price::from("1.00006"));
    assert_eq!(result[1].close, Price::from("1.00002"));
}

#[rstest]
fn test_add_bars_batch_containing_newer_bars_pushed(mut cache: Cache) {
    // a chronological batch newer than the cached front extends the series
    let bar_type = BarType::from("AUDUSD.SIM-1-MINUTE-BID-EXTERNAL");

    cache
        .add_bar(bar(bar_type, UnixNanos::from(150_000), "1.00001"))
        .unwrap();

    cache
        .add_bars(&[
            bar(bar_type, UnixNanos::from(1_000), "0.99998"),
            bar(bar_type, UnixNanos::from(100_000), "0.99999"),
            bar(bar_type, UnixNanos::from(200_000), "1.00002"),
            bar(bar_type, UnixNanos::from(300_000), "1.00003"),
        ])
        .unwrap();

    let result = cache.bars(&bar_type).unwrap();
    assert_eq!(result.len(), 3);
    let stamps: Vec<_> = result.iter().map(|b| b.ts_event).collect();
    assert_eq!(
        stamps,
        vec![
            UnixNanos::from(300_000),
            UnixNanos::from(200_000),
            UnixNanos::from(150_000),
        ]
    );
}

fn bar(bar_type: BarType, ts_event: UnixNanos, close: &str) -> Bar {
    Bar::new(
        bar_type,
        Price::from(close),
        Price::from(close),
        Price::from(close),
        Price::from(close),
        Quantity::from(100_000),
        ts_event,
        ts_event,
    )
}

// -- orders_emulated index tests ------------------------------------------------------------------

#[rstest]
fn test_add_emulated_order_indexes_in_orders_emulated(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from("1.00010"))
        .emulation_trigger(TriggerType::LastPrice)
        .build();

    cache.add_order(order.clone(), None, None, false).unwrap();

    assert!(
        cache
            .index
            .orders_emulated
            .contains(&order.client_order_id()),
        "Emulated order should be in orders_emulated index after add"
    );
    assert_eq!(cache.orders_emulated_count(None, None, None, None, None), 1);
}

#[rstest]
fn test_add_non_emulated_order_not_in_orders_emulated(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .build();

    cache.add_order(order.clone(), None, None, false).unwrap();

    assert!(
        !cache
            .index
            .orders_emulated
            .contains(&order.client_order_id()),
        "Non-emulated order should not be in orders_emulated index"
    );
    assert_eq!(cache.orders_emulated_count(None, None, None, None, None), 0);
}

#[rstest]
fn test_initialized_order_indexes_in_orders_active_local(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    cache.add_order(order.clone(), None, None, false).unwrap();

    assert!(
        cache
            .index
            .orders_active_local
            .contains(&order.client_order_id()),
        "Initialized order should be in orders_active_local index after add"
    );
    assert_eq!(
        cache.orders_active_local_count(None, None, None, None, None),
        1
    );

    let submitted = OrderEventAny::Submitted(OrderSubmitted::default());
    update_order_with_event(&mut cache, &mut order, submitted);

    assert!(
        !cache
            .index
            .orders_active_local
            .contains(&order.client_order_id()),
        "Submitted order should be removed from orders_active_local index"
    );
    assert_eq!(
        cache.orders_active_local_count(None, None, None, None, None),
        0
    );
}

#[rstest]
fn test_released_order_indexes_in_orders_active_local(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from("1.00010"))
        .emulation_trigger(TriggerType::LastPrice)
        .build();

    cache.add_order(order.clone(), None, None, false).unwrap();

    let released = build_order_released(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Price::from("1.00010"),
    );
    let mut order = order;
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Released(released));

    assert!(
        cache
            .index
            .orders_active_local
            .contains(&order.client_order_id()),
        "Released order should remain in orders_active_local index"
    );
    assert!(cache.is_order_active_local(&order.client_order_id()));
    assert_eq!(
        cache.orders_active_local_count(None, None, None, None, None),
        1
    );
}

#[rstest]
fn test_emulated_order_indexes_in_orders_active_local(mut cache: Cache, audusd_sim: CurrencyPair) {
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from("1.00010"))
        .emulation_trigger(TriggerType::LastPrice)
        .build();

    cache.add_order(order.clone(), None, None, false).unwrap();

    let emulated = build_order_emulated(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
    );
    let mut order = order;
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Emulated(emulated));

    assert!(
        cache
            .index
            .orders_active_local
            .contains(&order.client_order_id()),
        "Emulated order should remain in orders_active_local index"
    );
    assert!(cache.is_order_active_local(&order.client_order_id()));
    assert_eq!(
        cache.orders_active_local_count(None, None, None, None, None),
        1
    );
}

#[rstest]
fn test_update_released_order_removes_from_orders_emulated(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from("1.00010"))
        .emulation_trigger(TriggerType::LastPrice)
        .build();

    cache.add_order(order.clone(), None, None, false).unwrap();

    assert!(
        cache
            .index
            .orders_emulated
            .contains(&order.client_order_id()),
        "Emulated order should be in orders_emulated index after add"
    );

    // Apply released event (order sent to venue, no longer emulated)
    let released = build_order_released(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        Price::from("1.00010"),
    );
    let mut order = order;
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Released(released));

    assert!(
        !cache
            .index
            .orders_emulated
            .contains(&order.client_order_id()),
        "Released order should be removed from orders_emulated index"
    );
    assert_eq!(cache.orders_emulated_count(None, None, None, None, None), 0);
}

#[rstest]
fn test_update_closed_emulated_order_removes_from_orders_emulated(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(audusd_sim.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .trigger_price(Price::from("1.00010"))
        .emulation_trigger(TriggerType::LastPrice)
        .build();

    cache.add_order(order.clone(), None, None, false).unwrap();

    assert!(
        cache
            .index
            .orders_emulated
            .contains(&order.client_order_id()),
        "Emulated order should be in orders_emulated index after add"
    );

    // Apply emulated event first
    let emulated = build_order_emulated(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
    );
    let mut order = order;
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Emulated(emulated));

    // Order should still be emulated
    assert!(
        cache
            .index
            .orders_emulated
            .contains(&order.client_order_id()),
        "Order should still be in orders_emulated after emulated event"
    );

    // Apply canceled event (order is now closed)
    let canceled = build_order_canceled(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut order, OrderEventAny::Canceled(canceled));

    assert!(
        !cache
            .index
            .orders_emulated
            .contains(&order.client_order_id()),
        "Closed emulated order should be removed from orders_emulated index"
    );
    assert_eq!(cache.orders_emulated_count(None, None, None, None, None), 0);
}

// Covers the size-ordered intersection paths in `query_orders_in_bucket` /
// `count_orders_in_bucket` and the filter-discard regression in `orders_for_exec_algorithm`.

fn build_filter_order(
    instrument_id: InstrumentId,
    side: OrderSide,
    client_order_id: ClientOrderId,
    strategy_id: Option<StrategyId>,
    exec_algorithm_id: Option<ExecAlgorithmId>,
) -> OrderAny {
    let mut builder = OrderTestBuilder::new(OrderType::Limit);
    builder
        .instrument_id(instrument_id)
        .side(side)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from("1"))
        .client_order_id(client_order_id);

    if let Some(strategy_id) = strategy_id {
        builder.strategy_id(strategy_id);
    }

    if let Some(exec_algorithm_id) = exec_algorithm_id {
        builder
            .exec_algorithm_id(exec_algorithm_id)
            .exec_spawn_id(client_order_id);
    }

    builder.build()
}

fn promote_to_open(
    cache: &mut Cache,
    order: &mut OrderAny,
    account_id: AccountId,
    venue_order_id: VenueOrderId,
) {
    let submitted = TestOrderEventStubs::submitted(order, account_id);
    update_order_with_event(cache, order, submitted);
    let accepted = TestOrderEventStubs::accepted(order, account_id, venue_order_id);
    update_order_with_event(cache, order, accepted);
}

#[rstest]
fn test_exec_spawn_totals_exclude_closed_orders_when_active_only(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim);
    let account_id = AccountId::from("SIM-001");
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
    let exec_spawn_id = ClientOrderId::from("O-SPAWN-ACTIVE");

    let mut active_builder = OrderTestBuilder::new(OrderType::Limit);
    active_builder
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-SPAWN-CHILD-ACTIVE"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from("2"))
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(exec_spawn_id);
    let mut active_order = active_builder.build();

    let mut closed_builder = OrderTestBuilder::new(OrderType::Limit);
    closed_builder
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-SPAWN-CHILD-CLOSED"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from("3"))
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(exec_spawn_id);
    let mut closed_order = closed_builder.build();

    cache
        .add_order(active_order.clone(), None, None, false)
        .unwrap();
    cache
        .add_order(closed_order.clone(), None, None, false)
        .unwrap();
    promote_to_open(
        &mut cache,
        &mut active_order,
        account_id,
        VenueOrderId::from("V-SPAWN-ACTIVE"),
    );
    promote_to_open(
        &mut cache,
        &mut closed_order,
        account_id,
        VenueOrderId::from("V-SPAWN-CLOSED"),
    );
    let closed_fill = TestOrderEventStubs::filled(
        &closed_order,
        &instrument,
        Some(TradeId::from("T-SPAWN-CLOSED")),
        None,
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut closed_order, closed_fill);

    assert!(active_order.is_open());
    assert!(closed_order.is_closed());
    assert_eq!(
        cache.exec_spawn_total_quantity(&exec_spawn_id, false),
        Some(Quantity::from("5"))
    );
    assert_eq!(
        cache.exec_spawn_total_filled_qty(&exec_spawn_id, false),
        Some(Quantity::from("3"))
    );
    assert_eq!(
        cache.exec_spawn_total_leaves_qty(&exec_spawn_id, false),
        Some(Quantity::from("2"))
    );
    assert_eq!(
        cache.exec_spawn_total_quantity(&exec_spawn_id, true),
        Some(Quantity::from("2"))
    );
    assert_eq!(
        cache.exec_spawn_total_filled_qty(&exec_spawn_id, true),
        Some(Quantity::from("0"))
    );
    assert_eq!(
        cache.exec_spawn_total_leaves_qty(&exec_spawn_id, true),
        Some(Quantity::from("2"))
    );

    let active_fill = TestOrderEventStubs::filled(
        &active_order,
        &instrument,
        Some(TradeId::from("T-SPAWN-ACTIVE")),
        None,
        Some(Price::from("1.00000")),
        None,
        None,
        None,
        None,
        None,
    );
    update_order_with_event(&mut cache, &mut active_order, active_fill);

    assert!(active_order.is_closed());
    assert_eq!(cache.exec_spawn_total_quantity(&exec_spawn_id, true), None);
    assert_eq!(
        cache.exec_spawn_total_filled_qty(&exec_spawn_id, true),
        None
    );
    assert_eq!(
        cache.exec_spawn_total_leaves_qty(&exec_spawn_id, true),
        None
    );
}

fn order_id_set(orders: &[OrderRef<'_>]) -> AHashSet<ClientOrderId> {
    orders.iter().map(|o| o.client_order_id()).collect()
}

#[rstest]
fn test_orders_for_exec_algorithm_applies_filters(mut cache: Cache) {
    // Mixed universe: TWAP and VWAP across two venues / two instruments / two sides.
    // The filter discard regression in the original Rust port returned every TWAP order
    // regardless of venue/instrument/side; this test pins the corrected behavior.
    let venue_a = Venue::from("VENUE-A");
    let inst_a1 = InstrumentId::from("SYMBOL-1.VENUE-A");
    let inst_a2 = InstrumentId::from("SYMBOL-2.VENUE-A");
    let inst_b1 = InstrumentId::from("SYMBOL-1.VENUE-B");
    let twap = ExecAlgorithmId::from("TWAP");
    let vwap = ExecAlgorithmId::from("VWAP");

    let twap_a1_buy = build_filter_order(
        inst_a1,
        OrderSide::Buy,
        ClientOrderId::from("O-T-A1-BUY"),
        None,
        Some(twap),
    );
    let twap_a2_sell = build_filter_order(
        inst_a2,
        OrderSide::Sell,
        ClientOrderId::from("O-T-A2-SELL"),
        None,
        Some(twap),
    );
    let twap_b1_buy = build_filter_order(
        inst_b1,
        OrderSide::Buy,
        ClientOrderId::from("O-T-B1-BUY"),
        None,
        Some(twap),
    );
    let vwap_a1_buy = build_filter_order(
        inst_a1,
        OrderSide::Buy,
        ClientOrderId::from("O-V-A1-BUY"),
        None,
        Some(vwap),
    );
    let untagged_a1 = build_filter_order(
        inst_a1,
        OrderSide::Buy,
        ClientOrderId::from("O-UN-A1"),
        None,
        None,
    );

    for order in [
        &twap_a1_buy,
        &twap_a2_sell,
        &twap_b1_buy,
        &vwap_a1_buy,
        &untagged_a1,
    ] {
        cache.add_order(order.clone(), None, None, false).unwrap();
    }

    // No filter: all TWAP orders, regardless of venue or instrument
    assert_eq!(
        order_id_set(&cache.orders_for_exec_algorithm(&twap, None, None, None, None, None)),
        [
            twap_a1_buy.client_order_id(),
            twap_a2_sell.client_order_id(),
            twap_b1_buy.client_order_id(),
        ]
        .into_iter()
        .collect::<AHashSet<_>>()
    );

    // Venue filter: only VENUE-A TWAP orders
    assert_eq!(
        order_id_set(&cache.orders_for_exec_algorithm(
            &twap,
            Some(&venue_a),
            None,
            None,
            None,
            None,
        )),
        [
            twap_a1_buy.client_order_id(),
            twap_a2_sell.client_order_id()
        ]
        .into_iter()
        .collect::<AHashSet<_>>()
    );

    // Venue + instrument filter: pinpoints a single TWAP order
    assert_eq!(
        order_id_set(&cache.orders_for_exec_algorithm(
            &twap,
            Some(&venue_a),
            Some(&inst_a1),
            None,
            None,
            None,
        )),
        [twap_a1_buy.client_order_id()]
            .into_iter()
            .collect::<AHashSet<_>>()
    );

    // Side filter (Buy) excludes the Sell-side TWAP order
    assert_eq!(
        order_id_set(&cache.orders_for_exec_algorithm(
            &twap,
            None,
            None,
            None,
            None,
            Some(OrderSide::Buy),
        )),
        [twap_a1_buy.client_order_id(), twap_b1_buy.client_order_id()]
            .into_iter()
            .collect::<AHashSet<_>>()
    );

    // VWAP id sees only the VWAP-tagged order
    assert_eq!(
        order_id_set(&cache.orders_for_exec_algorithm(&vwap, None, None, None, None, None)),
        [vwap_a1_buy.client_order_id()]
            .into_iter()
            .collect::<AHashSet<_>>()
    );
}

#[rstest]
fn test_orders_for_exec_algorithm_unknown_id_returns_empty(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    let twap = ExecAlgorithmId::from("TWAP");
    let unknown = ExecAlgorithmId::from("UNKNOWN");
    let order = build_filter_order(
        audusd_sim.id,
        OrderSide::Buy,
        ClientOrderId::from("O-1"),
        None,
        Some(twap),
    );
    cache.add_order(order, None, None, false).unwrap();

    assert!(
        cache
            .orders_for_exec_algorithm(&unknown, None, None, None, None, None)
            .is_empty()
    );
}

#[rstest]
fn test_orders_for_exec_algorithm_unknown_venue_returns_empty(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    // Drives the FilterSources::Empty path inside query_orders_in_bucket: a filter is
    // provided but its index entry is missing, so the result must be empty regardless
    // of what is in the bucket.
    let twap = ExecAlgorithmId::from("TWAP");
    let other_venue = Venue::from("OTHER-VENUE");
    let order = build_filter_order(
        audusd_sim.id,
        OrderSide::Buy,
        ClientOrderId::from("O-1"),
        None,
        Some(twap),
    );
    cache.add_order(order, None, None, false).unwrap();

    assert!(
        cache
            .orders_for_exec_algorithm(&twap, Some(&other_venue), None, None, None, None)
            .is_empty()
    );
}

#[rstest]
fn test_client_order_ids_state_buckets_with_filters(mut cache: Cache) {
    // Universe: 4 orders across 2 venues × 2 instruments. Two are promoted to OPEN and
    // two stay INITIALIZED (active_local). Filter combinations exercise the size-ordered
    // intersection in `query_orders_in_bucket` against state-specific buckets, not just
    // the universal `index.orders` bucket exercised by `test_client_order_ids_filtering`.
    let venue_a = Venue::from("VENUE-A");
    let venue_b = Venue::from("VENUE-B");
    let inst_a = InstrumentId::from("SYMBOL-1.VENUE-A");
    let inst_b = InstrumentId::from("SYMBOL-1.VENUE-B");
    let account_id = AccountId::from("SIM-001");

    let mut o_a_open = build_filter_order(
        inst_a,
        OrderSide::Buy,
        ClientOrderId::from("O-A-OPEN"),
        None,
        None,
    );
    let mut o_b_open = build_filter_order(
        inst_b,
        OrderSide::Sell,
        ClientOrderId::from("O-B-OPEN"),
        None,
        None,
    );
    let o_a_init = build_filter_order(
        inst_a,
        OrderSide::Buy,
        ClientOrderId::from("O-A-INIT"),
        None,
        None,
    );
    let o_b_init = build_filter_order(
        inst_b,
        OrderSide::Sell,
        ClientOrderId::from("O-B-INIT"),
        None,
        None,
    );

    cache
        .add_order(o_a_open.clone(), None, None, false)
        .unwrap();
    cache
        .add_order(o_b_open.clone(), None, None, false)
        .unwrap();
    cache
        .add_order(o_a_init.clone(), None, None, false)
        .unwrap();
    cache
        .add_order(o_b_init.clone(), None, None, false)
        .unwrap();

    promote_to_open(
        &mut cache,
        &mut o_a_open,
        account_id,
        VenueOrderId::from("V-A-1"),
    );
    promote_to_open(
        &mut cache,
        &mut o_b_open,
        account_id,
        VenueOrderId::from("V-B-1"),
    );

    // No filter: open bucket has both promoted orders, active_local has both initialized
    assert_eq!(
        cache.client_order_ids_open(None, None, None, None),
        [o_a_open.client_order_id(), o_b_open.client_order_id()]
            .into_iter()
            .collect::<AHashSet<_>>()
    );
    assert_eq!(
        cache.client_order_ids_active_local(None, None, None, None),
        [o_a_init.client_order_id(), o_b_init.client_order_id()]
            .into_iter()
            .collect::<AHashSet<_>>()
    );

    // Venue filter: bucket fold restricts to the requested venue's slice of each state
    assert_eq!(
        cache.client_order_ids_open(Some(&venue_a), None, None, None),
        [o_a_open.client_order_id()]
            .into_iter()
            .collect::<AHashSet<_>>()
    );
    assert_eq!(
        cache.client_order_ids_active_local(Some(&venue_b), None, None, None),
        [o_b_init.client_order_id()]
            .into_iter()
            .collect::<AHashSet<_>>()
    );

    // Venue + instrument filter: same instrument in different states must not bleed
    // across buckets
    assert_eq!(
        cache.client_order_ids_open(Some(&venue_a), Some(&inst_a), None, None),
        [o_a_open.client_order_id()]
            .into_iter()
            .collect::<AHashSet<_>>()
    );
    assert!(
        cache
            .client_order_ids_open(Some(&venue_a), Some(&inst_b), None, None)
            .is_empty()
    );

    // Closed bucket has nothing yet
    assert!(
        cache
            .client_order_ids_closed(None, None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .client_order_ids_closed(Some(&venue_a), None, None, None)
            .is_empty()
    );
}

#[rstest]
fn test_orders_count_with_filters_and_side(mut cache: Cache) {
    // Drives `count_orders_in_bucket` through the Sets arm with side filtering. Existing
    // count tests in this file exercise only the no-filter no-side path.
    let venue_a = Venue::from("VENUE-A");
    let venue_b = Venue::from("VENUE-B");
    let inst_a = InstrumentId::from("SYMBOL-1.VENUE-A");
    let inst_b = InstrumentId::from("SYMBOL-1.VENUE-B");
    let strategy = StrategyId::from("S-FILTER-001");
    let account_id = AccountId::from("SIM-001");

    let mut buy_a = build_filter_order(
        inst_a,
        OrderSide::Buy,
        ClientOrderId::from("O-BUY-A"),
        Some(strategy),
        None,
    );
    let mut sell_a = build_filter_order(
        inst_a,
        OrderSide::Sell,
        ClientOrderId::from("O-SELL-A"),
        Some(strategy),
        None,
    );
    let mut buy_b = build_filter_order(
        inst_b,
        OrderSide::Buy,
        ClientOrderId::from("O-BUY-B"),
        Some(strategy),
        None,
    );

    cache.add_order(buy_a.clone(), None, None, false).unwrap();
    cache.add_order(sell_a.clone(), None, None, false).unwrap();
    cache.add_order(buy_b.clone(), None, None, false).unwrap();

    promote_to_open(
        &mut cache,
        &mut buy_a,
        account_id,
        VenueOrderId::from("V-1"),
    );
    promote_to_open(
        &mut cache,
        &mut sell_a,
        account_id,
        VenueOrderId::from("V-2"),
    );
    promote_to_open(
        &mut cache,
        &mut buy_b,
        account_id,
        VenueOrderId::from("V-3"),
    );

    // No filter, no side
    assert_eq!(cache.orders_open_count(None, None, None, None, None), 3);

    // Venue filter
    assert_eq!(
        cache.orders_open_count(Some(&venue_a), None, None, None, None),
        2
    );
    assert_eq!(
        cache.orders_open_count(Some(&venue_b), None, None, None, None),
        1
    );

    // Venue + instrument filter
    assert_eq!(
        cache.orders_open_count(Some(&venue_a), Some(&inst_a), None, None, None),
        2
    );

    // Strategy filter (all orders share the strategy)
    assert_eq!(
        cache.orders_open_count(None, None, Some(&strategy), None, None),
        3
    );

    // Side filter alone (Unfiltered + side branch)
    assert_eq!(
        cache.orders_open_count(None, None, None, None, Some(OrderSide::Buy)),
        2
    );
    assert_eq!(
        cache.orders_open_count(None, None, None, None, Some(OrderSide::Sell)),
        1
    );

    // Venue + side (Sets + side branch)
    assert_eq!(
        cache.orders_open_count(Some(&venue_a), None, None, None, Some(OrderSide::Buy)),
        1
    );
    assert_eq!(
        cache.orders_open_count(Some(&venue_a), None, None, None, Some(OrderSide::Sell)),
        1
    );
    assert_eq!(
        cache.orders_open_count(Some(&venue_b), None, None, None, Some(OrderSide::Sell)),
        0
    );

    // Total count with side filter applies across all buckets the same way
    assert_eq!(
        cache.orders_total_count(None, None, None, None, Some(OrderSide::Buy)),
        2
    );

    // Unknown venue: FilterSources::Empty path returns 0
    let unknown = Venue::from("OTHER");
    assert_eq!(
        cache.orders_open_count(Some(&unknown), None, None, None, None),
        0
    );
    assert_eq!(
        cache.orders_open_count(Some(&unknown), Some(&inst_a), None, None, None),
        0
    );
}

#[rstest]
fn test_unknown_filter_returns_empty_across_query_methods(
    mut cache: Cache,
    audusd_sim: CurrencyPair,
) {
    // Pins the FilterSources::Empty path: when a filter argument names a key that does
    // not appear in the corresponding index, the result is unconditionally empty.
    let order = build_filter_order(
        audusd_sim.id,
        OrderSide::Buy,
        ClientOrderId::from("O-1"),
        None,
        None,
    );
    cache.add_order(order, None, None, false).unwrap();

    let unknown_venue = Venue::from("OTHER-VENUE");
    let unknown_instrument = InstrumentId::from("SYMBOL-NONE.NOWHERE");
    let unknown_strategy = StrategyId::from("S-UNKNOWN");

    assert!(
        cache
            .client_order_ids(Some(&unknown_venue), None, None, None)
            .is_empty()
    );
    assert!(
        cache
            .client_order_ids(None, Some(&unknown_instrument), None, None)
            .is_empty()
    );
    assert!(
        cache
            .client_order_ids(None, None, Some(&unknown_strategy), None)
            .is_empty()
    );
    assert!(
        cache
            .client_order_ids_active_local(Some(&unknown_venue), None, None, None)
            .is_empty()
    );
    assert_eq!(
        cache.orders_total_count(Some(&unknown_venue), None, None, None, None),
        0
    );
    assert_eq!(
        cache.orders_active_local_count(Some(&unknown_venue), None, None, None, None),
        0
    );
}

#[rstest]
fn test_position_filters_with_state_and_side(mut cache: Cache) {
    // Mirrors the order coverage for positions. Builds two open positions on different
    // venues and a closed position on venue A; asserts filter and side branches against
    // `position_*_ids` and `positions_*_count`.
    fn make_pair(id_str: &str) -> CurrencyPair {
        CurrencyPair::builder()
            .instrument_id(InstrumentId::from(id_str))
            .raw_symbol(Symbol::from(id_str))
            .base_currency(Currency::USD())
            .quote_currency(Currency::EUR())
            .price_precision(2)
            .size_precision(4)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.0001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap()
    }

    let venue_a = Venue::from("VENUE-A");
    let venue_b = Venue::from("VENUE-B");
    let instr_a = make_pair("PAIR-1.VENUE-A");
    let instr_b = make_pair("PAIR-1.VENUE-B");

    let order_a = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instr_a.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1"))
        .build();

    let fill_a = match TestOrderEventStubs::filled(
        &order_a,
        &InstrumentAny::CurrencyPair(instr_a.clone()),
        None,
        Some(PositionId::new("POS-A")),
        None,
        None,
        None,
        Some(Money::from("0 EUR")),
        None,
        None,
    ) {
        OrderEventAny::Filled(f) => f,
        _ => unreachable!(),
    };

    let mut pos_a_long = Position::new(&InstrumentAny::CurrencyPair(instr_a), fill_a);
    pos_a_long.id = PositionId::new("POS-A");
    assert_eq!(pos_a_long.side, PositionSide::Long);

    let order_b = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instr_b.id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1"))
        .build();

    let fill_b = match TestOrderEventStubs::filled(
        &order_b,
        &InstrumentAny::CurrencyPair(instr_b.clone()),
        None,
        Some(PositionId::new("POS-B")),
        None,
        None,
        None,
        Some(Money::from("0 EUR")),
        None,
        None,
    ) {
        OrderEventAny::Filled(f) => f,
        _ => unreachable!(),
    };

    let mut pos_b_short = Position::new(&InstrumentAny::CurrencyPair(instr_b), fill_b);
    pos_b_short.id = PositionId::new("POS-B");
    assert_eq!(pos_b_short.side, PositionSide::Short);

    let mut pos_a_closed = pos_a_long.clone();
    pos_a_closed.id = PositionId::new("POS-A-CLOSED");
    pos_a_closed.side = PositionSide::Flat;
    pos_a_closed.ts_closed = Some(UnixNanos::from(1));

    cache.add_position(&pos_a_long, OmsType::Netting).unwrap();
    cache.add_position(&pos_b_short, OmsType::Netting).unwrap();
    cache.add_position(&pos_a_closed, OmsType::Netting).unwrap();
    // Open ids: filter by venue
    assert_eq!(
        cache.position_open_ids(Some(&venue_a), None, None, None),
        [pos_a_long.id].into_iter().collect::<AHashSet<_>>()
    );
    assert_eq!(
        cache.position_open_ids(Some(&venue_b), None, None, None),
        [pos_b_short.id].into_iter().collect::<AHashSet<_>>()
    );

    // Closed ids: only the flagged position on venue A
    assert_eq!(
        cache.position_closed_ids(None, None, None, None),
        [pos_a_closed.id].into_iter().collect::<AHashSet<_>>()
    );
    assert_eq!(
        cache.position_closed_ids(Some(&venue_a), None, None, None),
        [pos_a_closed.id].into_iter().collect::<AHashSet<_>>()
    );
    assert!(
        cache
            .position_closed_ids(Some(&venue_b), None, None, None)
            .is_empty()
    );
    assert_eq!(
        cache.position(&pos_a_long.id).unwrap().side,
        PositionSide::Long
    );
    assert_eq!(
        cache.position(&pos_b_short.id).unwrap().side,
        PositionSide::Short
    );
    assert_eq!(
        cache.position(&pos_a_closed.id).unwrap().side,
        PositionSide::Flat
    );

    assert_eq!(cache.positions_open_count(None, None, None, None, None), 2);
    assert_eq!(
        cache.positions_open_count(Some(&venue_a), None, None, None, None),
        1
    );
    assert_eq!(cache.positions_total_count(None, None, None, None, None), 3);
    assert_eq!(
        cache.positions_closed_count(None, None, None, None, None),
        1
    );
    assert_eq!(
        cache.positions_open_count(None, None, None, None, Some(PositionSide::Long)),
        1
    );
    assert_eq!(
        cache.positions_open_count(None, None, None, None, Some(PositionSide::Short)),
        1
    );
    assert_eq!(
        cache.positions_open_count(None, None, None, None, Some(PositionSide::Flat)),
        0
    );
    assert_eq!(
        cache.positions_closed_count(None, None, None, None, Some(PositionSide::Flat)),
        1
    );
    assert_eq!(
        cache.positions_total_count(None, None, None, None, Some(PositionSide::Long)),
        1
    );
    assert_eq!(
        cache.positions_total_count(None, None, None, None, Some(PositionSide::Short)),
        1
    );
    assert_eq!(
        cache.positions_total_count(None, None, None, None, Some(PositionSide::Flat)),
        1
    );
    assert!(cache.has_positions_open(None, None, None, None, Some(PositionSide::Long)));
    assert!(cache.has_positions_open(None, None, None, None, Some(PositionSide::Short)));
    assert!(!cache.has_positions_open(None, None, None, None, Some(PositionSide::Flat)));
    assert!(cache.has_positions_closed(None, None, None, None, Some(PositionSide::Flat)));
    assert!(cache.has_positions(None, None, None, None, Some(PositionSide::Long)));
    assert!(cache.has_positions(None, None, None, None, Some(PositionSide::Short)));
    assert!(cache.has_positions(None, None, None, None, Some(PositionSide::Flat)));
    assert_eq!(
        cache.positions_open_count(Some(&venue_a), None, None, None, Some(PositionSide::Long),),
        1
    );
    assert_eq!(
        cache.positions_open_count(Some(&venue_a), None, None, None, Some(PositionSide::Short),),
        0
    );
    assert!(cache.has_positions_open(Some(&venue_a), None, None, None, Some(PositionSide::Long),));
    assert!(
        !cache.has_positions_open(Some(&venue_a), None, None, None, Some(PositionSide::Short),)
    );

    // Unknown filter -> empty / 0
    let unknown = Venue::from("OTHER");
    assert!(
        cache
            .position_open_ids(Some(&unknown), None, None, None)
            .is_empty()
    );
    assert_eq!(
        cache.positions_open_count(Some(&unknown), None, None, None, None),
        0
    );
}

// Pins the semantic invariants of the new `has_*`, `_view`, and `iter_*` query API
// families against the existing owned/`_count` methods. A wrong-bucket binding or
// inverted intersection in any wrapper would break one of these consistency checks.

fn populate_orders_universe(
    cache: &mut Cache,
) -> (Venue, Venue, InstrumentId, InstrumentId, StrategyId) {
    let venue_a = Venue::from("VENUE-A");
    let venue_b = Venue::from("VENUE-B");
    let inst_a = InstrumentId::from("SYMBOL-1.VENUE-A");
    let inst_b = InstrumentId::from("SYMBOL-1.VENUE-B");
    let strategy = StrategyId::from("S-CONS-001");
    let account_id = AccountId::from("SIM-001");

    let mut o_a_open = build_filter_order(
        inst_a,
        OrderSide::Buy,
        ClientOrderId::from("O-A-OPEN"),
        Some(strategy),
        None,
    );
    let mut o_b_open = build_filter_order(
        inst_b,
        OrderSide::Sell,
        ClientOrderId::from("O-B-OPEN"),
        Some(strategy),
        None,
    );
    let o_a_init = build_filter_order(
        inst_a,
        OrderSide::Buy,
        ClientOrderId::from("O-A-INIT"),
        Some(strategy),
        None,
    );
    let o_b_init = build_filter_order(
        inst_b,
        OrderSide::Sell,
        ClientOrderId::from("O-B-INIT"),
        Some(strategy),
        None,
    );

    cache
        .add_order(o_a_open.clone(), None, None, false)
        .unwrap();
    cache
        .add_order(o_b_open.clone(), None, None, false)
        .unwrap();
    cache.add_order(o_a_init, None, None, false).unwrap();
    cache.add_order(o_b_init, None, None, false).unwrap();

    promote_to_open(
        cache,
        &mut o_a_open,
        account_id,
        VenueOrderId::from("V-A-1"),
    );
    promote_to_open(
        cache,
        &mut o_b_open,
        account_id,
        VenueOrderId::from("V-B-1"),
    );

    (venue_a, venue_b, inst_a, inst_b, strategy)
}

fn assert_orders_apis_consistent(
    cache: &Cache,
    venue: Option<&Venue>,
    instrument: Option<&InstrumentId>,
    strategy: Option<&StrategyId>,
) {
    macro_rules! check_bucket {
        ($owned:ident, $view:ident, $iter:ident, $count:ident, $has:ident, $label:literal) => {{
            let owned = cache.$owned(venue, instrument, strategy, None);
            let view = cache.$view(venue, instrument, strategy, None);
            let iter: AHashSet<ClientOrderId> =
                cache.$iter(venue, instrument, strategy, None).collect();
            let count = cache.$count(venue, instrument, strategy, None, None);
            let has = cache.$has(venue, instrument, strategy, None, None);

            assert_eq!(
                view.as_ref(),
                &owned,
                "view != owned for {} / {venue:?} / {instrument:?} / {strategy:?}",
                $label,
            );
            assert_eq!(
                iter, owned,
                "iter.collect != owned for {} / {venue:?} / {instrument:?} / {strategy:?}",
                $label,
            );
            assert_eq!(
                count,
                owned.len(),
                "count != owned.len() for {} / {venue:?} / {instrument:?} / {strategy:?}",
                $label,
            );
            assert_eq!(
                has,
                !owned.is_empty(),
                "has != !owned.is_empty() for {} / {venue:?} / {instrument:?} / {strategy:?}",
                $label,
            );
        }};
    }

    check_bucket!(
        client_order_ids,
        client_order_ids_view,
        iter_client_order_ids,
        orders_total_count,
        has_orders,
        "all"
    );
    check_bucket!(
        client_order_ids_open,
        client_order_ids_open_view,
        iter_client_order_ids_open,
        orders_open_count,
        has_orders_open,
        "open"
    );
    check_bucket!(
        client_order_ids_closed,
        client_order_ids_closed_view,
        iter_client_order_ids_closed,
        orders_closed_count,
        has_orders_closed,
        "closed"
    );
    check_bucket!(
        client_order_ids_active_local,
        client_order_ids_active_local_view,
        iter_client_order_ids_active_local,
        orders_active_local_count,
        has_orders_active_local,
        "active_local"
    );
    check_bucket!(
        client_order_ids_emulated,
        client_order_ids_emulated_view,
        iter_client_order_ids_emulated,
        orders_emulated_count,
        has_orders_emulated,
        "emulated"
    );
    check_bucket!(
        client_order_ids_inflight,
        client_order_ids_inflight_view,
        iter_client_order_ids_inflight,
        orders_inflight_count,
        has_orders_inflight,
        "inflight"
    );
}

#[rstest]
fn test_orders_query_apis_are_consistent(mut cache: Cache) {
    let (venue_a, venue_b, inst_a, inst_b, strategy) = populate_orders_universe(&mut cache);

    let combos: [(Option<&Venue>, Option<&InstrumentId>, Option<&StrategyId>); 7] = [
        (None, None, None),
        (Some(&venue_a), None, None),
        (Some(&venue_b), None, None),
        (None, Some(&inst_a), None),
        (Some(&venue_a), Some(&inst_a), None),
        (Some(&venue_a), Some(&inst_b), None),
        (None, None, Some(&strategy)),
    ];

    for (venue, instrument, strategy_filter) in combos {
        assert_orders_apis_consistent(&cache, venue, instrument, strategy_filter);
    }
}

fn assert_positions_apis_consistent(
    cache: &Cache,
    venue: Option<&Venue>,
    instrument: Option<&InstrumentId>,
    strategy: Option<&StrategyId>,
) {
    macro_rules! check_bucket {
        ($owned:ident, $view:ident, $iter:ident, $count:ident, $has:ident, $label:literal) => {{
            let owned = cache.$owned(venue, instrument, strategy, None);
            let view = cache.$view(venue, instrument, strategy, None);
            let iter: AHashSet<PositionId> =
                cache.$iter(venue, instrument, strategy, None).collect();
            let count = cache.$count(venue, instrument, strategy, None, None);
            let has = cache.$has(venue, instrument, strategy, None, None);

            assert_eq!(view.as_ref(), &owned, "view != owned for {}", $label);
            assert_eq!(iter, owned, "iter.collect != owned for {}", $label);
            assert_eq!(count, owned.len(), "count != owned.len() for {}", $label);
            assert_eq!(
                has,
                !owned.is_empty(),
                "has != !owned.is_empty() for {}",
                $label,
            );
        }};
    }

    check_bucket!(
        position_ids,
        position_ids_view,
        iter_position_ids,
        positions_total_count,
        has_positions,
        "all"
    );
    check_bucket!(
        position_open_ids,
        position_open_ids_view,
        iter_position_open_ids,
        positions_open_count,
        has_positions_open,
        "open"
    );
    check_bucket!(
        position_closed_ids,
        position_closed_ids_view,
        iter_position_closed_ids,
        positions_closed_count,
        has_positions_closed,
        "closed"
    );
}

#[rstest]
fn test_positions_query_apis_are_consistent(mut cache: Cache) {
    fn make_pair(id_str: &str) -> CurrencyPair {
        CurrencyPair::builder()
            .instrument_id(InstrumentId::from(id_str))
            .raw_symbol(Symbol::from(id_str))
            .base_currency(Currency::USD())
            .quote_currency(Currency::EUR())
            .price_precision(2)
            .size_precision(4)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.0001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap()
    }

    let venue_a = Venue::from("VENUE-A");
    let venue_b = Venue::from("VENUE-B");
    let instr_a = make_pair("PAIR-1.VENUE-A");
    let instr_b = make_pair("PAIR-1.VENUE-B");

    let order_a = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instr_a.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1"))
        .build();

    let fill_a = match TestOrderEventStubs::filled(
        &order_a,
        &InstrumentAny::CurrencyPair(instr_a.clone()),
        None,
        Some(PositionId::new("POS-A")),
        None,
        None,
        None,
        None,
        None,
        None,
    ) {
        OrderEventAny::Filled(f) => f,
        _ => unreachable!(),
    };

    let pos_a = Position::new(&InstrumentAny::CurrencyPair(instr_a), fill_a);

    let order_b = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instr_b.id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1"))
        .build();

    let fill_b = match TestOrderEventStubs::filled(
        &order_b,
        &InstrumentAny::CurrencyPair(instr_b.clone()),
        None,
        Some(PositionId::new("POS-B")),
        None,
        None,
        None,
        None,
        None,
        None,
    ) {
        OrderEventAny::Filled(f) => f,
        _ => unreachable!(),
    };

    let pos_b = Position::new(&InstrumentAny::CurrencyPair(instr_b), fill_b);

    let mut pos_a_closed = pos_a.clone();
    pos_a_closed.id = PositionId::new("POS-A-CLOSED");
    pos_a_closed.side = PositionSide::Flat;
    pos_a_closed.ts_closed = Some(UnixNanos::from(1));

    cache.add_position(&pos_a, OmsType::Netting).unwrap();
    cache.add_position(&pos_b, OmsType::Netting).unwrap();
    cache.add_position(&pos_a_closed, OmsType::Netting).unwrap();
    cache.update_position(&pos_a_closed).unwrap();

    let combos: [(Option<&Venue>, Option<&InstrumentId>); 5] = [
        (None, None),
        (Some(&venue_a), None),
        (Some(&venue_b), None),
        (Some(&venue_a), Some(&pos_a.instrument_id)),
        (None, Some(&pos_b.instrument_id)),
    ];

    for (venue, instrument) in combos {
        assert_positions_apis_consistent(&cache, venue, instrument, None);
    }
}

#[rstest]
fn test_has_orders_with_side_filter(mut cache: Cache) {
    // Mixed-side universe so side filtering can flip results
    let venue_a = Venue::from("VENUE-A");
    let inst_a = InstrumentId::from("SYMBOL-1.VENUE-A");
    let strategy = StrategyId::from("S-SIDE-001");
    let account_id = AccountId::from("SIM-001");

    let mut buy = build_filter_order(
        inst_a,
        OrderSide::Buy,
        ClientOrderId::from("O-BUY"),
        Some(strategy),
        None,
    );
    let mut sell = build_filter_order(
        inst_a,
        OrderSide::Sell,
        ClientOrderId::from("O-SELL"),
        Some(strategy),
        None,
    );
    cache.add_order(buy.clone(), None, None, false).unwrap();
    cache.add_order(sell.clone(), None, None, false).unwrap();
    promote_to_open(&mut cache, &mut buy, account_id, VenueOrderId::from("V-1"));
    promote_to_open(&mut cache, &mut sell, account_id, VenueOrderId::from("V-2"));

    let cases: [(Option<&Venue>, Option<OrderSide>, bool); 5] = [
        (None, None, true),
        (None, Some(OrderSide::Buy), true),
        (None, Some(OrderSide::Sell), true),
        (Some(&venue_a), Some(OrderSide::Buy), true),
        (Some(&Venue::from("OTHER")), Some(OrderSide::Buy), false),
    ];

    for (venue, side, expected) in cases {
        assert_eq!(
            cache.has_orders_open(venue, None, None, None, side),
            expected,
            "has_orders_open mismatch for venue={venue:?} side={side:?}",
        );
        assert_eq!(
            cache.has_orders_open(venue, None, None, None, side),
            cache.orders_open_count(venue, None, None, None, side) > 0,
            "has_orders_open != count > 0 for venue={venue:?} side={side:?}",
        );
        assert_eq!(
            cache.has_orders_active_local(venue, None, None, None, side),
            cache.orders_active_local_count(venue, None, None, None, side) > 0,
            "has_orders_active_local != count > 0 for venue={venue:?} side={side:?}",
        );
    }
}

#[rstest]
fn test_unknown_filter_consistent_across_new_apis(mut cache: Cache, audusd_sim: CurrencyPair) {
    // Same fixture shape as the existing unknown-filter test, but pinned against the new
    // `has_*`, `_view`, and `iter_*` API families to lock the FilterSources::Empty path.
    let order = build_filter_order(
        audusd_sim.id,
        OrderSide::Buy,
        ClientOrderId::from("O-1"),
        None,
        None,
    );
    cache.add_order(order, None, None, false).unwrap();

    let unknown_venue = Venue::from("OTHER-VENUE");
    let unknown_instrument = InstrumentId::from("SYMBOL-NONE.NOWHERE");
    let unknown_strategy = StrategyId::from("S-UNKNOWN");

    // has_*: should all be false
    assert!(!cache.has_orders(Some(&unknown_venue), None, None, None, None));
    assert!(!cache.has_orders_active_local(Some(&unknown_venue), None, None, None, None));
    assert!(!cache.has_orders_active_local(None, Some(&unknown_instrument), None, None, None));
    assert!(!cache.has_orders_active_local(None, None, Some(&unknown_strategy), None, None));

    // _view: should be Cow::Owned(empty)
    let view_venue = cache.client_order_ids_view(Some(&unknown_venue), None, None, None);
    assert!(view_venue.is_empty());
    assert!(matches!(view_venue, Cow::Owned(_)));
    let view_active =
        cache.client_order_ids_active_local_view(Some(&unknown_venue), None, None, None);
    assert!(view_active.is_empty());
    assert!(matches!(view_active, Cow::Owned(_)));

    // iter_*: should be empty
    assert_eq!(
        cache
            .iter_client_order_ids(Some(&unknown_venue), None, None, None)
            .count(),
        0,
    );
    assert_eq!(
        cache
            .iter_client_order_ids_active_local(Some(&unknown_venue), None, None, None)
            .count(),
        0,
    );
}

#[rstest]
fn test_view_returns_borrowed_when_unfiltered(mut cache: Cache, audusd_sim: CurrencyPair) {
    // Loaded so the bucket is non-empty; the borrow check is independent of contents
    let order = build_filter_order(
        audusd_sim.id,
        OrderSide::Buy,
        ClientOrderId::from("O-1"),
        None,
        None,
    );
    cache.add_order(order, None, None, false).unwrap();

    // Each unfiltered view must return a borrow that points at the corresponding index entry
    macro_rules! check_borrow {
        ($view:ident, $bucket:ident) => {{
            let view = cache.$view(None, None, None, None);
            match &view {
                Cow::Borrowed(set) => assert!(
                    std::ptr::eq(*set, &cache.index.$bucket),
                    "{} should borrow from index.{}",
                    stringify!($view),
                    stringify!($bucket),
                ),
                Cow::Owned(_) => panic!(
                    "{} should return Cow::Borrowed when unfiltered",
                    stringify!($view),
                ),
            }
        }};
    }

    check_borrow!(client_order_ids_view, orders);
    check_borrow!(client_order_ids_open_view, orders_open);
    check_borrow!(client_order_ids_closed_view, orders_closed);
    check_borrow!(client_order_ids_active_local_view, orders_active_local);
    check_borrow!(client_order_ids_emulated_view, orders_emulated);
    check_borrow!(client_order_ids_inflight_view, orders_inflight);
    check_borrow!(position_ids_view, positions);
    check_borrow!(position_open_ids_view, positions_open);
    check_borrow!(position_closed_ids_view, positions_closed);
}

#[rstest]
fn test_cache_api_borrow_conflict_is_distinct_from_missing_data() {
    let cell = RefCell::new(Cache::new(None, None));
    let api = CacheApi::new(&cell);
    let id = ClientOrderId::from("BORROW-ORDER");
    let guard = cell.borrow_mut();
    let lookup_error = api.try_order(&id).unwrap_err();
    let get_error = api.get("borrow-key").unwrap_err();
    drop(guard);

    assert_eq!(
        lookup_error,
        OrderLookupError::Access(ComponentAccessError::ReadConflict {
            resource: "cache",
            operation: "try_order",
        })
    );
    assert_eq!(
        get_error.downcast_ref::<ComponentAccessError>(),
        Some(&ComponentAccessError::ReadConflict {
            resource: "cache",
            operation: "get",
        })
    );
    assert_eq!(api.try_order(&id), Err(OrderLookupError::not_found(id)));
    assert_eq!(api.get("borrow-key").unwrap(), None);
}

#[rstest]
#[case("try_account")]
#[case("try_currency")]
#[case("try_instrument")]
#[case("try_synthetic")]
#[case("try_order_book")]
#[case("try_own_order_book")]
#[case("try_order_list")]
#[case("try_position")]
fn test_cache_api_lookup_borrow_conflict(#[case] operation: &'static str) {
    let cell = RefCell::new(Cache::new(None, None));
    let api = CacheApi::new(&cell);
    let _guard = cell.borrow_mut();

    let expected = ComponentAccessError::ReadConflict {
        resource: "cache",
        operation,
    };

    match operation {
        "try_account" => assert_eq!(
            api.try_account(&AccountId::from("SIM-001")).unwrap_err(),
            AccountLookupError::Access(expected)
        ),
        "try_currency" => assert_eq!(
            api.try_currency(&Ustr::from("USD")).unwrap_err(),
            CurrencyLookupError::Access(expected)
        ),
        "try_instrument" => assert_eq!(
            api.try_instrument(&InstrumentId::from("AUD/USD.SIM"))
                .unwrap_err(),
            InstrumentLookupError::Access(expected)
        ),
        "try_synthetic" => assert_eq!(
            api.try_synthetic(&InstrumentId::from("SYNTH.SYNTH"))
                .unwrap_err(),
            SyntheticInstrumentLookupError::Access(expected)
        ),
        "try_order_book" => assert_eq!(
            api.try_order_book(&InstrumentId::from("AUD/USD.SIM"))
                .unwrap_err(),
            OrderBookLookupError::Access(expected)
        ),
        "try_own_order_book" => assert_eq!(
            api.try_own_order_book(&InstrumentId::from("AUD/USD.SIM"))
                .unwrap_err(),
            OwnOrderBookLookupError::Access(expected)
        ),
        "try_order_list" => assert_eq!(
            api.try_order_list(&OrderListId::from("OL-001"))
                .unwrap_err(),
            OrderListLookupError::Access(expected)
        ),
        "try_position" => assert_eq!(
            api.try_position(&PositionId::from("P-001")).unwrap_err(),
            PositionLookupError::Access(expected)
        ),
        _ => unreachable!(),
    }
}

#[rstest]
#[should_panic(expected = "Cannot read cache during cache read: it is already mutably borrowed")]
fn test_cache_api_infallible_borrow_conflict_panics_with_context() {
    let cell = RefCell::new(Cache::new(None, None));
    let api = CacheApi::new(&cell);
    let _guard = cell.borrow_mut();
    let _ = api.order(&ClientOrderId::from("BORROW-ORDER"));
}

#[cfg(feature = "defi")]
#[rstest]
fn test_token_currency_does_not_replace_cached_legacy_code() {
    let token = Token::new(
        Arc::new(Chain::new(Blockchain::Ethereum, 812_401)),
        "0x3141592653589793238462643383279502884197"
            .parse()
            .unwrap(),
        "Registered token".into(),
        "CACHELEGACY".into(),
        6,
    );

    let code = TokenCurrency::from(&token).code();
    let legacy = Currency::new(code.as_str(), 6, 0, "Legacy currency", CurrencyType::Crypto);
    let mut cache = Cache::default();
    cache.add_currency(legacy).unwrap();
    let currency = token.currency().unwrap();

    let error = cache.add_currency(currency).unwrap_err();
    let retained = cache.currency(&legacy.code).unwrap();

    assert_eq!(
        error.to_string(),
        format!("Legacy currency occupies token code {code}")
    );
    assert_eq!(retained.code, legacy.code);
    assert_eq!(retained.precision, 6);
    assert_eq!(retained.iso4217, 0);
    assert_eq!(retained.name, "Legacy currency");
    assert_eq!(retained.currency_type, CurrencyType::Crypto);
}

#[rstest]
#[case(1)]
#[case(3)]
fn test_custom_data_history_is_bounded_in_reverse_insertion_order(#[case] capacity: usize) {
    let mut cache = cache_with_data_capacity(capacity, 2);
    let data = [30, 10, 40, 20].map(|ts| stub_custom_data(ts, ts as i64, None, None));
    let data_type = &data[0].data_type;
    assert_eq!(cache.custom_data(data_type), None);
    assert_eq!(cache.custom_data_at_index(data_type, 0), None);
    assert_eq!(cache.custom_data_count(data_type), 0);
    assert_eq!(cache.custom_data_types().len(), 0);
    assert_eq!(
        cache.custom_data_history(data_type),
        Vec::<CustomData>::new()
    );

    for item in &data {
        cache.add_custom_data(item.clone());
    }

    let expected: Vec<_> = data.iter().rev().take(capacity).cloned().collect();
    assert_eq!(cache.custom_data_history(data_type), expected);
    assert_eq!(cache.custom_data(data_type), Some(&data[3]));
    assert_eq!(cache.custom_data_count(data_type), capacity);
    assert_eq!(
        cache.custom_data_types().collect::<Vec<_>>(),
        vec![data_type]
    );

    for (index, item) in expected.iter().enumerate() {
        assert_eq!(cache.custom_data_at_index(data_type, index), Some(item));
    }

    assert_eq!(cache.custom_data_at_index(data_type, capacity), None);
    assert_eq!(cache.custom_data_at_index(data_type, usize::MAX), None);
}

#[rstest]
fn test_custom_data_histories_are_isolated_by_topic() {
    let mut cache = cache_with_data_capacity(1, 2);

    let data = [
        stub_custom_data(1, 11, None, None),
        stub_custom_data(2, 22, None, Some("A.SIM".into())),
        stub_custom_data(3, 33, None, Some("B.SIM".into())),
        stub_custom_data(
            4,
            44,
            Some(serde_json::from_value(json!({"source": "a"})).unwrap()),
            None,
        ),
        stub_custom_data(
            5,
            55,
            Some(serde_json::from_value(json!({"source": "b"})).unwrap()),
            None,
        ),
    ];

    for item in &data {
        cache.add_custom_data(item.clone());
    }

    let other_type = CustomData::new(
        Arc::clone(&data[0].data),
        DataType::new("Other", None, None),
    );

    cache.add_custom_data(other_type.clone());
    for item in data.iter().chain(std::iter::once(&other_type)) {
        let equivalent = item.data_type.topic().parse::<DataType>().unwrap();
        assert_eq!(cache.custom_data(&equivalent), Some(item));
        assert_eq!(cache.custom_data_history(&equivalent), vec![item.clone()]);
    }
}

#[rstest]
#[case(true)]
#[case(false)]
fn test_reset_clears_custom_data(#[case] drop_instruments_on_reset: bool) {
    let config = CacheConfig {
        drop_instruments_on_reset,
        ..Default::default()
    };

    let mut cache = Cache::new(Some(config), None);
    let data = stub_custom_data(1, 11, None, None);
    cache.add_custom_data(data.clone());

    cache.reset();

    assert_eq!(cache.custom_data(&data.data_type), None);
    assert_eq!(cache.custom_data_at_index(&data.data_type, 0), None);
    assert_eq!(
        cache.custom_data_history(&data.data_type),
        Vec::<CustomData>::new()
    );
}

#[rstest]
fn test_purge_instrument_removes_only_its_custom_data(audusd_sim: CurrencyPair) {
    let mut cache = cache();
    let instrument_id = audusd_sim.id;
    cache.add_instrument(audusd_sim.into()).unwrap();

    let data = [
        stub_custom_data(1, 11, None, Some(instrument_id.to_string())),
        stub_custom_data(2, 22, None, Some("OTHER.SIM".into())),
        stub_custom_data(3, 33, None, None),
        stub_custom_data(4, 44, None, Some(format!("{instrument_id}-OTHER"))),
        stub_custom_data(
            5,
            55,
            Some(
                serde_json::from_value(json!({"instrument_id": instrument_id.to_string()}))
                    .unwrap(),
            ),
            None,
        ),
    ];

    for item in &data {
        cache.add_custom_data(item.clone());
    }

    cache.purge_instrument(instrument_id);

    assert_eq!(cache.custom_data(&data[0].data_type), None);

    for item in &data[1..] {
        assert_eq!(cache.custom_data(&item.data_type), Some(item));
    }
}

#[rstest]
fn test_custom_data_reads_are_available_through_cache_facades() {
    let cell = Rc::new(RefCell::new(cache_with_data_capacity(2, 1)));

    let data = [
        stub_custom_data(10, 11, None, None),
        stub_custom_data(1, 22, None, None),
    ];

    for item in &data {
        cell.borrow_mut().add_custom_data(item.clone());
    }

    let data_type = &data[0].data_type;
    let api = CacheApi::new(&cell);
    let snapshot = api.custom_data_history(data_type);
    let latest = api.custom_data(data_type);
    let previous = api.custom_data_at_index(data_type, 1);
    let missing = api.custom_data_at_index(data_type, 2);
    let view = super::CacheView::new(Rc::clone(&cell));
    assert_eq!(view.borrow().custom_data(data_type), Some(&data[1]));

    cell.borrow_mut().reset();

    assert_eq!(snapshot, vec![data[1].clone(), data[0].clone()]);
    assert_eq!(latest, Some(data[1].clone()));
    assert_eq!(previous, Some(data[0].clone()));
    assert_eq!(missing, None);
    assert_eq!(api.custom_data(data_type), None);
    assert_eq!(api.custom_data_history(data_type), Vec::<CustomData>::new());
}
