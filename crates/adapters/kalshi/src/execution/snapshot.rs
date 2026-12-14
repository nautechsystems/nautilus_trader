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

//! Collects scoped REST execution snapshots and recovery evidence.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
};

use nautilus_core::{
    UnixNanos,
    datetime::{NANOSECONDS_IN_SECOND, try_datetime_to_unix_nanos},
    time::get_atomic_clock_realtime,
};
use nautilus_model::{
    enums::OrderStatus as LocalOrderStatus,
    identifiers::{InstrumentId, TradeId},
    instruments::BinaryOption,
    orders::OrderAny,
};
use rust_decimal::Decimal;

use super::context::FillNotice;
use crate::{
    common::enums::{OrderStatusFilter, PositionSettlementStatus},
    http::{
        client::KalshiHttpClient,
        error::KalshiHttpError,
        models::{Field, Fill, HistoricalCutoff, MarketPosition, Order, OrderStatus},
        parse::Pagination,
        query::{
            AccountQuery, FillsQuery, HistoricalPositionsQuery, HistoryQuery, OrdersQuery,
            PositionsQuery,
        },
    },
};

const RECOVERY_MAX_PAGES: u32 = 100;

struct RecoveryFillSource<'a> {
    http: &'a KalshiHttpClient,
    account: &'a AccountQuery,
    cutoff: &'a HistoricalCutoff,
}

/// Complete REST source collection for one subaccount and shard.
///
/// Records retain the venue's values and omissions. Separate requests are not an atomic account
/// snapshot. Settled positions are historical evidence, not current exposure or synthetic fills.
/// For nonzero subaccounts, orders and fills require explicit matching subaccount identity.
#[derive(Debug)]
pub struct KalshiExecutionSnapshot {
    /// Orders retained for the shard, including resting orders, orders inside the lookback,
    /// and orders linked to retained fills.
    pub orders: Vec<Order>,
    /// Fills for the shard within the optional lookback and no later than `ts_init`.
    pub fills: Vec<Fill>,
    /// Current positions for the shard from the live positions endpoint.
    pub positions: Vec<MarketPosition>,
    /// Settled-position evidence for the shard from live and historical sources, not current exposure.
    pub positions_settled: Vec<MarketPosition>,
    /// Venue cutoffs used to route live and historical collection.
    pub cutoff: HistoricalCutoff,
    /// Inclusive start of the order and fill lookback, or `None` for unbounded history.
    pub lookback_start: Option<UnixNanos>,
    /// Report initialization timestamp. [`collect_snapshot`] captures it before source requests.
    pub ts_init: UnixNanos,
}

/// Collects execution evidence without inventing missing command metadata.
///
/// Open orders and current positions have no history bound. Closed orders include every collected
/// fill's order, including orders updated before the requested window. Live reads precede archive
/// reads to cover forward handoffs. Each source must exhaust pagination; conflicts fail collection.
/// The original initialization timestamp precedes all requests and survives collection unchanged.
///
/// # Errors
///
/// Returns an error if bounds or timestamps are invalid, pagination is incomplete, records conflict
/// or lack scope, fills lack order evidence, or any source fails.
pub async fn collect_snapshot(
    http: &KalshiHttpClient,
    account: &AccountQuery,
    lookback_start: Option<UnixNanos>,
    max_pages: u32,
) -> Result<KalshiExecutionSnapshot, KalshiHttpError> {
    let ts_init = get_atomic_clock_realtime().get_time_ns();
    collect_snapshot_at(http, account, lookback_start, max_pages, ts_init, |_| {
        Ok(false)
    })
    .await
}

pub(super) async fn collect_snapshot_at(
    http: &KalshiHttpClient,
    account: &AccountQuery,
    lookback_start: Option<UnixNanos>,
    max_pages: u32,
    ts_init: UnixNanos,
    mismatched_fill: impl Fn(&Fill) -> Result<bool, KalshiHttpError>,
) -> Result<KalshiExecutionSnapshot, KalshiHttpError> {
    if max_pages == 0 || lookback_start.is_some_and(|start| start > ts_init) {
        return Err(KalshiHttpError::Validation(
            "invalid execution snapshot window or page budget",
        ));
    }

    let cutoff = http.get_historical_cutoff().await?;

    if !matches!(cutoff.market_positions_last_updated_ts, Field::Value(_)) {
        return Err(KalshiHttpError::Parse(
            "missing position history coverage".into(),
        ));
    }

    let mut orders = collect_orders(http, account, None, max_pages).await?;

    let retained_fills = collect_fills(
        http,
        &FillsQuery {
            exchange_index: account.exchange_index,
            subaccount: account.subaccount,
            ..Default::default()
        },
        lookback_start,
        ts_init,
        &cutoff,
        max_pages,
    )
    .await?;

    for fill in &retained_fills {
        if !orders.contains_key(&fill.order_id) && mismatched_fill(fill)? {
            recover_order(
                http,
                account,
                &fill.order_id,
                &fill.ticker,
                max_pages,
                &mut orders,
            )
            .await?;
        }
    }
    let retained_orders = retain_orders(orders, &retained_fills, lookback_start, &[])?;

    let (positions, positions_settled) = collect_positions(http, account, None, max_pages).await?;
    Ok(KalshiExecutionSnapshot {
        orders: retained_orders,
        fills: retained_fills,
        positions,
        positions_settled,
        cutoff,
        lookback_start,
        ts_init,
    })
}

fn retain_orders<'a>(
    orders: HashMap<String, Order>,
    fills: impl IntoIterator<Item = &'a Fill>,
    lookback_start: Option<UnixNanos>,
    owned: &[OrderAny],
) -> Result<Vec<Order>, KalshiHttpError> {
    use nautilus_model::orders::Order as _;

    let venue_ids: Vec<_> = owned
        .iter()
        .filter_map(|order| order.venue_order_id())
        .collect();
    let mut required_orders: HashSet<_> = venue_ids.iter().map(|id| id.as_str()).collect();

    for fill in fills {
        let Some(order) = orders.get(&fill.order_id) else {
            return Err(KalshiHttpError::Parse(
                "fill has no authoritative order evidence".into(),
            ));
        };

        if order.ticker != fill.ticker || fill.ticker != fill.market_ticker {
            return Err(KalshiHttpError::Parse(
                "fill and order market identities differ".into(),
            ));
        }

        required_orders.insert(fill.order_id.as_str());
    }

    let mut retained_orders = Vec::new();

    for order in orders.into_values() {
        let retain = order.status == OrderStatus::Resting
            || required_orders.contains(order.order_id.as_str());
        if retain || lookback_start.is_none() {
            retained_orders.push(order);
            continue;
        }

        let timestamp = timestamp(&order.last_update_time)?;
        if lookback_start.is_some_and(|start| timestamp >= start) {
            retained_orders.push(order);
        }
    }

    retained_orders.sort_by(|a, b| a.order_id.cmp(&b.order_id));
    Ok(retained_orders)
}

pub(super) async fn collect_recovery_snapshot(
    http: &KalshiHttpClient,
    account: &AccountQuery,
    start: UnixNanos,
    tracked: &[InstrumentId],
    owned: &[OrderAny],
    fill_notices: impl Fn() -> Result<(HashMap<TradeId, FillNotice>, HashSet<TradeId>), KalshiHttpError>,
    mismatched_fill: impl Fn(&Fill) -> Result<bool, KalshiHttpError>,
) -> Result<(KalshiExecutionSnapshot, Vec<Fill>), KalshiHttpError> {
    use nautilus_model::orders::Order as _;

    let max_pages = RECOVERY_MAX_PAGES;
    let cutoff = http.get_historical_cutoff().await?;

    if !matches!(cutoff.market_positions_last_updated_ts, Field::Value(_)) {
        return Err(KalshiHttpError::Parse(
            "missing position history coverage".into(),
        ));
    }

    let mut orders = collect_orders_window(http, account, None, Some(start), max_pages).await?;

    let resting = collect_orders_live(
        http,
        &OrdersQuery {
            status: Some(OrderStatusFilter::Resting),
            exchange_index: account.exchange_index,
            subaccount: account.subaccount,
            ..Default::default()
        },
        max_pages,
    )
    .await?;

    for order in resting.into_values() {
        merge(&mut orders, order.order_id.clone(), order)?;
    }

    let mut fills = collect_fills(
        http,
        &FillsQuery {
            exchange_index: account.exchange_index,
            subaccount: account.subaccount,
            ..Default::default()
        },
        Some(start),
        get_atomic_clock_realtime().get_time_ns(),
        &cutoff,
        max_pages,
    )
    .await?;

    for context in owned {
        if let Some(id) = context.venue_order_id() {
            recover_order(
                http,
                account,
                id.as_str(),
                context.instrument_id().symbol.as_str(),
                max_pages,
                &mut orders,
            )
            .await?;
        }
    }

    let (notices, accounted) = fill_notices()?;
    recover_submitted_orders(http, account, owned, &notices, &mut orders).await?;

    for fill in &fills {
        if mismatched_fill(fill)? {
            continue;
        }
        recover_order(
            http,
            account,
            &fill.order_id,
            &fill.ticker,
            max_pages,
            &mut orders,
        )
        .await?;
    }

    let displaced_fills = recover_order_fills(
        RecoveryFillSource {
            http,
            account,
            cutoff: &cutoff,
        },
        &orders,
        owned,
        &mut fills,
        &notices,
        &accounted,
        &mismatched_fill,
    )
    .await?;
    let mut eligible = Vec::new();

    for fill in &fills {
        if !mismatched_fill(fill)? {
            eligible.push(fill);
        }
    }
    let orders = retain_orders(orders, eligible, Some(start), owned)?;
    let positions = collect_positions_current(http, account, None, max_pages).await?;
    let mut targets: HashSet<_> = tracked.iter().map(|id| id.symbol.to_string()).collect();
    targets.extend(fills.iter().map(|fill| fill.ticker.clone()));
    for position in &positions {
        targets.remove(&position.ticker);
    }

    let mut positions_settled = Vec::new();
    for ticker in targets {
        positions_settled
            .extend(collect_positions_settled(http, account, Some(&ticker), max_pages).await?);
    }

    positions_settled.sort_by(|a, b| a.ticker.cmp(&b.ticker));
    Ok((
        KalshiExecutionSnapshot {
            orders,
            fills,
            positions,
            positions_settled,
            cutoff,
            lookback_start: Some(start),
            ts_init: get_atomic_clock_realtime().get_time_ns(),
        },
        displaced_fills,
    ))
}

async fn recover_submitted_orders(
    http: &KalshiHttpClient,
    account: &AccountQuery,
    owned: &[OrderAny],
    notices: &HashMap<TradeId, FillNotice>,
    orders: &mut HashMap<String, Order>,
) -> Result<(), KalshiHttpError> {
    use nautilus_model::orders::Order as _;

    let submitted: Vec<_> = owned
        .iter()
        .filter(|context| {
            context.status() == LocalOrderStatus::Submitted
                && context.venue_order_id().is_none()
                && !orders
                    .values()
                    .any(|order| order.client_order_id == context.client_order_id().as_str())
        })
        .collect();
    let mut attempted = HashSet::new();

    for notice in notices.values() {
        let Some(id) = notice.order else {
            continue;
        };

        if orders.contains_key(id.as_str())
            || !submitted.iter().any(|context| {
                notice
                    .instrument
                    .is_none_or(|market| market == context.instrument_id())
            })
            || !attempted.insert(id)
        {
            continue;
        }

        let order = match http.get_order(id.as_str()).await {
            Ok(response) => response.order,
            Err(
                KalshiHttpError::Status(404)
                | KalshiHttpError::Http { status: 404, .. }
                | KalshiHttpError::Venue { status: 404, .. },
            ) => continue,
            Err(e) => return Err(e),
        };
        validate_order_scope(&order, account, false)?;
        if order.order_id != id.as_str() {
            return Err(KalshiHttpError::Parse(
                "recovery order lookup identity mismatch".into(),
            ));
        }

        if submitted.iter().any(|context| {
            order.client_order_id == context.client_order_id().as_str()
                && order.ticker == context.instrument_id().symbol.as_str()
                && notice
                    .instrument
                    .is_none_or(|market| market == context.instrument_id())
        }) {
            orders.insert(order.order_id.clone(), order);
        }
    }
    Ok(())
}

async fn recover_order(
    http: &KalshiHttpClient,
    account: &AccountQuery,
    id: &str,
    ticker: &str,
    max_pages: u32,
    orders: &mut HashMap<String, Order>,
) -> Result<(), KalshiHttpError> {
    if orders.contains_key(id) {
        return Ok(());
    }

    match http.get_order(id).await {
        Ok(response) => {
            validate_order_scope(&response.order, account, false)?;
            if response.order.order_id != id || response.order.ticker != ticker {
                return Err(KalshiHttpError::Parse(
                    "recovery order lookup identity mismatch".into(),
                ));
            }
            merge(orders, response.order.order_id.clone(), response.order)?;
        }
        Err(
            KalshiHttpError::Status(404)
            | KalshiHttpError::Http { status: 404, .. }
            | KalshiHttpError::Venue { status: 404, .. },
        ) => {
            for order in collect_orders(http, account, Some(ticker), max_pages)
                .await?
                .into_values()
            {
                merge(orders, order.order_id.clone(), order)?;
            }
        }
        Err(e) => return Err(e),
    }

    Ok(())
}

async fn recover_order_fills(
    RecoveryFillSource {
        http,
        account,
        cutoff,
    }: RecoveryFillSource<'_>,
    orders: &HashMap<String, Order>,
    owned: &[OrderAny],
    fills: &mut Vec<Fill>,
    notices: &HashMap<TradeId, FillNotice>,
    accounted: &HashSet<TradeId>,
    mismatched_fill: &impl Fn(&Fill) -> Result<bool, KalshiHttpError>,
) -> Result<Vec<Fill>, KalshiHttpError> {
    use nautilus_model::orders::Order as _;
    let mut retained: HashMap<_, _> = fills
        .drain(..)
        .map(|fill| (fill.fill_id.clone(), fill))
        .collect();
    let mut displaced_fills = Vec::new();

    for context in owned {
        let order = if let Some(id) = context.venue_order_id() {
            orders.get(id.as_str())
        } else if context.status() == LocalOrderStatus::Submitted {
            let mut candidates = orders
                .values()
                .filter(|order| order.client_order_id == context.client_order_id().as_str());
            let candidate = candidates.next();

            if candidates.next().is_some() {
                return Err(KalshiHttpError::Parse(
                    "ambiguous private submitted order identity".into(),
                ));
            }

            candidate.filter(|order| {
                order.ticker == context.instrument_id().symbol.as_str()
                    && notices.values().any(|notice| {
                        notice.order.is_some_and(|id| id.as_str() == order.order_id)
                            && notice
                                .instrument
                                .is_none_or(|id| id == context.instrument_id())
                    })
            })
        } else {
            None
        };

        let Some(order) = order else {
            continue;
        };

        let needs_correction = notices.iter().any(|(id, notice)| {
            notice.order.is_some_and(|id| id.as_str() == order.order_id)
                && notice
                    .instrument
                    .is_none_or(|id| id == context.instrument_id())
                && !accounted.contains(id)
                && retained
                    .get(id.as_str())
                    .is_none_or(|fill| !notice.matches_fill(fill))
        });

        if !needs_correction && order.fill_count_fp.0 <= context.filled_qty().as_decimal() {
            continue;
        }

        let query = FillsQuery {
            ticker: Some(order.ticker.clone()),
            order_id: Some(order.order_id.clone()),
            exchange_index: account.exchange_index,
            subaccount: account.subaccount,
            ..Default::default()
        };

        for fill in collect_fills_window(
            http,
            &query,
            Some(context.ts_init()),
            get_atomic_clock_realtime().get_time_ns(),
            cutoff,
            RECOVERY_MAX_PAGES,
            true,
        )
        .await?
        {
            if let Some(displaced) = merge_fill_candidate(&mut retained, fill, mismatched_fill)? {
                displaced_fills.push(displaced);
            }
        }
    }

    *fills = retained.into_values().collect();
    fills.sort_by(|a, b| a.fill_id.cmp(&b.fill_id));
    Ok(displaced_fills)
}

pub(super) async fn supplement_mass_fills(
    http: &KalshiHttpClient,
    account: &AccountQuery,
    snapshot: &mut KalshiExecutionSnapshot,
    max_pages: u32,
    mismatched_fill: &impl Fn(&Fill) -> Result<bool, KalshiHttpError>,
) -> Result<(), KalshiHttpError> {
    let mut counts = HashMap::<_, Decimal>::new();
    for fill in &snapshot.fills {
        let count = counts.entry(fill.order_id.as_str()).or_default();
        *count = count
            .checked_add(fill.count_fp.0)
            .ok_or_else(|| KalshiHttpError::Parse("fill count overflow".into()))?;
    }

    let mut retained = HashMap::new();
    let mut targets = VecDeque::new();

    for order in &snapshot.orders {
        let created = timestamp(&order.created_time)?;
        if timestamp(&order.last_update_time)? > snapshot.ts_init {
            continue;
        }

        retained.insert(order.order_id.as_str(), order);
        let count = counts
            .get(order.order_id.as_str())
            .copied()
            .unwrap_or_default();

        if count > order.fill_count_fp.0
            || (snapshot.lookback_start.is_none_or(|start| created >= start)
                && count < order.fill_count_fp.0)
        {
            targets.push_back(order);
        }
    }

    let broad: HashMap<_, _> = snapshot
        .fills
        .iter()
        .map(|fill| (fill.fill_id.as_str(), fill))
        .collect();
    let mut queried = HashSet::new();
    let mut scoped = HashMap::new();

    while let Some(order) = targets.pop_front() {
        if !queried.insert(order.order_id.as_str()) {
            continue;
        }

        let query = FillsQuery {
            order_id: Some(order.order_id.clone()),
            ticker: Some(order.ticker.clone()),
            exchange_index: account.exchange_index,
            subaccount: account.subaccount,
            ..Default::default()
        };
        let fills = collect_fills_window(
            http,
            &query,
            snapshot.lookback_start,
            snapshot.ts_init,
            &snapshot.cutoff,
            max_pages,
            true,
        )
        .await?;

        for fill in fills {
            if let Some(other) = broad.get(fill.fill_id.as_str())
                && other.order_id != fill.order_id
                && let Some(order) = retained.get(other.order_id.as_str())
            {
                targets.push_back(order);
            }
            let _ = merge_fill_candidate(&mut scoped, fill, mismatched_fill)?;
        }
    }

    if scoped.is_empty() {
        return Ok(());
    }

    let mut fills: HashMap<_, _> = snapshot
        .fills
        .drain(..)
        .map(|fill| (fill.fill_id.clone(), fill))
        .collect();

    for fill in scoped.into_values() {
        let _ = merge_fill_candidate(&mut fills, fill, mismatched_fill)?;
    }

    let mut fills = fills
        .into_values()
        .map(|fill| Ok((timestamp(&fill.created_time)?, fill)))
        .collect::<Result<Vec<_>, KalshiHttpError>>()?;
    fills.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.fill_id.cmp(&b.1.fill_id)));
    snapshot.fills = fills.into_iter().map(|(_, fill)| fill).collect();
    Ok(())
}

fn merge_fill_candidate(
    retained: &mut HashMap<String, Fill>,
    fill: Fill,
    mismatched_fill: &impl Fn(&Fill) -> Result<bool, KalshiHttpError>,
) -> Result<Option<Fill>, KalshiHttpError> {
    if let Some(existing) = retained.get_mut(&fill.fill_id)
        && existing.order_id != fill.order_id
        && same_execution(existing, &fill)
    {
        let existing_rejected = mismatched_fill(existing)?;
        let incoming_rejected = mismatched_fill(&fill)?;
        if incoming_rejected {
            return Ok(Some(fill));
        }

        if existing_rejected {
            return Ok(Some(std::mem::replace(existing, fill)));
        }
    }

    merge(retained, fill.fill_id.clone(), fill)?;
    Ok(None)
}

fn same_execution(a: &Fill, b: &Fill) -> bool {
    a.fill_id == b.fill_id
        && a.trade_id == b.trade_id
        && a.exchange_index == b.exchange_index
        && a.ticker == b.ticker
        && a.market_ticker == b.market_ticker
        && a.created_time == b.created_time
        && a.count_fp == b.count_fp
        && a.book_side == b.book_side
        && a.outcome_side == b.outcome_side
        && a.yes_price_dollars == b.yes_price_dollars
        && a.no_price_dollars == b.no_price_dollars
        && a.fee_cost == b.fee_cost
        && a.is_taker == b.is_taker
}

pub(super) async fn collect_orders(
    http: &KalshiHttpClient,
    account: &AccountQuery,
    ticker: Option<&str>,
    max_pages: u32,
) -> Result<HashMap<String, Order>, KalshiHttpError> {
    collect_orders_window(http, account, ticker, None, max_pages).await
}

async fn collect_orders_window(
    http: &KalshiHttpClient,
    account: &AccountQuery,
    ticker: Option<&str>,
    start: Option<UnixNanos>,
    max_pages: u32,
) -> Result<HashMap<String, Order>, KalshiHttpError> {
    let min_ts =
        start.map(|start| (start.as_u64() / NANOSECONDS_IN_SECOND).saturating_sub(1) as i64);

    let mut orders = collect_orders_live(
        http,
        &OrdersQuery {
            ticker: ticker.map(String::from),
            min_ts,
            exchange_index: account.exchange_index,
            subaccount: account.subaccount,
            ..Default::default()
        },
        max_pages,
    )
    .await?;

    let mut archived_orders = HashMap::new();
    collect_pages(
        max_pages,
        &mut archived_orders,
        |order: &Order| order.order_id.clone(),
        |cursor| async move {
            let page = http
                .get_historical_orders(&HistoryQuery {
                    ticker: ticker.map(String::from),
                    min_ts,
                    cursor,
                    limit: Some(1000),
                    subaccount: account.subaccount,
                    ..Default::default()
                })
                .await?;

            let empty = page.orders.is_empty();
            Ok((page.orders, page.cursor, empty))
        },
    )
    .await?;

    for order in archived_orders.into_values() {
        if validate_order_scope(&order, account, true)? {
            merge(&mut orders, order.order_id.clone(), order)?;
        }
    }

    Ok(orders)
}

async fn collect_orders_live(
    http: &KalshiHttpClient,
    query: &OrdersQuery,
    max_pages: u32,
) -> Result<HashMap<String, Order>, KalshiHttpError> {
    let mut orders = HashMap::new();
    collect_pages(
        max_pages,
        &mut orders,
        |order: &Order| order.order_id.clone(),
        |cursor| async move {
            let page = http
                .get_orders(&OrdersQuery {
                    cursor,
                    limit: Some(1000),
                    ..query.clone()
                })
                .await?;

            let empty = page.orders.is_empty();
            Ok((page.orders, page.cursor, empty))
        },
    )
    .await?;

    for order in orders.values() {
        validate_order_scope(
            order,
            &AccountQuery {
                subaccount: query.subaccount,
                exchange_index: query.exchange_index,
            },
            false,
        )?;
    }

    Ok(orders)
}

pub(super) async fn collect_fills(
    http: &KalshiHttpClient,
    query: &FillsQuery,
    lookback_start: Option<UnixNanos>,
    ts_init: UnixNanos,
    cutoff: &HistoricalCutoff,
    max_pages: u32,
) -> Result<Vec<Fill>, KalshiHttpError> {
    collect_fills_window(
        http,
        query,
        lookback_start,
        ts_init,
        cutoff,
        max_pages,
        false,
    )
    .await
}

async fn collect_fills_window(
    http: &KalshiHttpClient,
    query: &FillsQuery,
    lookback_start: Option<UnixNanos>,
    ts_init: UnixNanos,
    cutoff: &HistoricalCutoff,
    max_pages: u32,
    scoped: bool,
) -> Result<Vec<Fill>, KalshiHttpError> {
    let account = AccountQuery {
        subaccount: query.subaccount,
        exchange_index: query.exchange_index,
    };

    let exchange_index = query.exchange_index;
    let start = lookback_start.map(|value| (value.as_u64() / NANOSECONDS_IN_SECOND) as i64);
    let end = (ts_init.as_u64() / NANOSECONDS_IN_SECOND + 1) as i64;
    let mut fills = HashMap::new();
    let live_start = Some(
        start
            .unwrap_or(0)
            .max(cutoff.trades_created_ts.as_second())
            .saturating_sub(1)
            .max(0),
    );
    collect_pages(
        max_pages,
        &mut fills,
        |fill: &Fill| format!("{}:{}", fill.exchange_index, fill.fill_id),
        |cursor| async move {
            let page = http
                .get_fills(&FillsQuery {
                    ticker: query.ticker.clone(),
                    order_id: query.order_id.clone(),
                    cursor,
                    limit: Some(1000),
                    min_ts: live_start,
                    max_ts: Some(end),
                    subaccount: account.subaccount,
                    exchange_index,
                })
                .await?;

            let empty = page.fills.is_empty();
            Ok((page.fills, page.cursor, empty))
        },
    )
    .await?;

    for fill in fills.values() {
        validate_fill_scope(fill, &account, false)?;
    }

    // The historical endpoint accepts a ticker but has no order filter.
    let matches_order = |fill: &Fill| {
        !scoped
            || (query.order_id.as_deref() == Some(fill.order_id.as_str())
                && query.ticker.as_deref() == Some(fill.ticker.as_str()))
    };
    fills.retain(|_, fill| matches_order(fill));

    let mut archived_fills = HashMap::new();
    collect_pages(
        max_pages,
        &mut archived_fills,
        |fill: &Fill| format!("{}:{}", fill.exchange_index, fill.fill_id),
        |cursor| async move {
            let page = http
                .get_historical_fills(&HistoryQuery {
                    ticker: query.ticker.clone(),
                    cursor,
                    limit: Some(1000),
                    min_ts: start.map(|start| start.saturating_sub(1).max(0)),
                    max_ts: Some(end),
                    subaccount: account.subaccount,
                })
                .await?;

            let empty = page.fills.is_empty();
            Ok((page.fills, page.cursor, empty))
        },
    )
    .await?;

    for fill in archived_fills.into_values() {
        if validate_fill_scope(&fill, &account, true)? && matches_order(&fill) {
            let key = format!("{}:{}", fill.exchange_index, fill.fill_id);
            merge(&mut fills, key, fill)?;
        }
    }

    let mut retained_fills = Vec::new();

    for fill in fills.into_values() {
        let timestamp = timestamp(&fill.created_time)?;
        if lookback_start.is_none_or(|start| timestamp >= start) && timestamp <= ts_init {
            retained_fills.push((timestamp, fill));
        }
    }

    retained_fills.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.fill_id.cmp(&b.1.fill_id)));
    let retained_fills: Vec<_> = retained_fills.into_iter().map(|(_, fill)| fill).collect();
    Ok(retained_fills)
}

pub(super) async fn collect_positions_current(
    http: &KalshiHttpClient,
    account: &AccountQuery,
    ticker: Option<&str>,
    max_pages: u32,
) -> Result<Vec<MarketPosition>, KalshiHttpError> {
    let mut positions = HashMap::new();
    collect_pages(
        max_pages,
        &mut positions,
        |position: &MarketPosition| position.ticker.clone(),
        |cursor| async move {
            let page = http
                .get_positions(&PositionsQuery {
                    ticker: ticker.map(String::from),
                    cursor,
                    limit: Some(1000),
                    subaccount: account.subaccount,
                    exchange_index: account.exchange_index,
                    ..Default::default()
                })
                .await?;

            let empty = page.market_positions.is_empty() && page.event_positions.is_empty();
            Ok((page.market_positions, page.cursor, empty))
        },
    )
    .await?;

    if positions
        .values()
        .any(|p| i64::from(p.exchange_index) != i64::from(account.exchange_index))
    {
        return Err(KalshiHttpError::Parse(
            "current position shard mismatch".into(),
        ));
    }

    let mut positions: Vec<_> = positions.into_values().collect();
    positions.sort_by(|a, b| a.ticker.cmp(&b.ticker));
    Ok(positions)
}

async fn collect_positions(
    http: &KalshiHttpClient,
    account: &AccountQuery,
    ticker: Option<&str>,
    max_pages: u32,
) -> Result<(Vec<MarketPosition>, Vec<MarketPosition>), KalshiHttpError> {
    let positions = collect_positions_current(http, account, ticker, max_pages).await?;
    let positions_settled = collect_positions_settled(http, account, ticker, max_pages).await?;
    Ok((positions, positions_settled))
}

async fn collect_positions_settled(
    http: &KalshiHttpClient,
    account: &AccountQuery,
    ticker: Option<&str>,
    max_pages: u32,
) -> Result<Vec<MarketPosition>, KalshiHttpError> {
    let mut positions_settled = HashMap::new();
    collect_pages(
        max_pages,
        &mut positions_settled,
        |position: &MarketPosition| format!("{}:{}", position.exchange_index, position.ticker),
        |cursor| async move {
            let page = http
                .get_positions(&PositionsQuery {
                    ticker: ticker.map(String::from),
                    cursor,
                    limit: Some(1000),
                    settlement_status: Some(PositionSettlementStatus::Settled),
                    subaccount: account.subaccount,
                    exchange_index: account.exchange_index,
                    ..Default::default()
                })
                .await?;

            let empty = page.market_positions.is_empty() && page.event_positions.is_empty();
            Ok((page.market_positions, page.cursor, empty))
        },
    )
    .await?;

    if positions_settled
        .values()
        .any(|p| i64::from(p.exchange_index) != i64::from(account.exchange_index))
    {
        return Err(KalshiHttpError::Parse(
            "settled position shard mismatch".into(),
        ));
    }

    collect_pages(
        max_pages,
        &mut positions_settled,
        |position: &MarketPosition| format!("{}:{}", position.exchange_index, position.ticker),
        |cursor| async move {
            let page = http
                .get_historical_positions(&HistoricalPositionsQuery {
                    ticker: ticker.map(String::from),
                    cursor,
                    limit: Some(1000),
                    subaccount: account.subaccount,
                    ..Default::default()
                })
                .await?;

            let empty = page.market_positions.is_empty() && page.event_positions.is_empty();
            Ok((page.market_positions, page.cursor, empty))
        },
    )
    .await?;

    let mut positions_settled: Vec<_> = positions_settled
        .into_values()
        .filter(|p| i64::from(p.exchange_index) == i64::from(account.exchange_index))
        .collect();
    positions_settled.sort_by(|a, b| a.ticker.cmp(&b.ticker));
    Ok(positions_settled)
}

async fn collect_pages<T, F, Fut>(
    max_pages: u32,
    records: &mut HashMap<String, T>,
    identity: fn(&T) -> String,
    mut fetch: F,
) -> Result<(), KalshiHttpError>
where
    T: PartialEq,
    F: FnMut(Option<String>) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Field<String>, bool), KalshiHttpError>>,
{
    let mut cursor = None;
    let mut pagination = Pagination::new(None);

    for _ in 0..max_pages {
        let (page, next, empty) = fetch(cursor).await?;
        for record in page {
            let key = identity(&record);
            if key.is_empty() {
                return Err(KalshiHttpError::Parse(
                    "missing execution record identity".into(),
                ));
            }

            merge(records, key, record)?;
        }

        cursor = pagination.advance(next, empty)?;
        if cursor.is_none() {
            return Ok(());
        }
    }

    Err(KalshiHttpError::Pagination(
        "execution snapshot page budget exhausted",
    ))
}

fn merge<T: PartialEq>(
    records: &mut HashMap<String, T>,
    key: String,
    record: T,
) -> Result<(), KalshiHttpError> {
    if let Some(existing) = records.get(&key) {
        if *existing != record {
            return Err(KalshiHttpError::Parse(
                "conflicting execution record".into(),
            ));
        }
    } else {
        records.insert(key, record);
    }

    Ok(())
}

pub(super) fn validate_order_scope(
    order: &Order,
    account: &AccountQuery,
    archived: bool,
) -> Result<bool, KalshiHttpError> {
    if matches!(order.subaccount_number, Field::Value(value) if i64::from(value) != i64::from(account.subaccount))
    {
        return Err(KalshiHttpError::Parse("order subaccount mismatch".into()));
    }

    if account.subaccount != 0 && !matches!(order.subaccount_number, Field::Value(_)) {
        return Err(KalshiHttpError::Parse(
            "missing order subaccount identity".into(),
        ));
    }

    let Field::Value(shard) = order.exchange_index else {
        return Err(KalshiHttpError::Parse(
            "missing order shard identity".into(),
        ));
    };

    if i64::from(shard) == i64::from(account.exchange_index) {
        Ok(true)
    } else if archived {
        Ok(false)
    } else {
        Err(KalshiHttpError::Parse("live order shard mismatch".into()))
    }
}

fn validate_fill_scope(
    fill: &Fill,
    account: &AccountQuery,
    archived: bool,
) -> Result<bool, KalshiHttpError> {
    if fill.fill_id.is_empty() || fill.order_id.is_empty() || fill.trade_id.is_empty() {
        return Err(KalshiHttpError::Parse("missing fill identity".into()));
    }

    if matches!(fill.subaccount_number, Field::Value(value) if i64::from(value) != i64::from(account.subaccount))
    {
        return Err(KalshiHttpError::Parse("fill subaccount mismatch".into()));
    }

    if account.subaccount != 0 && !matches!(fill.subaccount_number, Field::Value(_)) {
        return Err(KalshiHttpError::Parse(
            "missing fill subaccount identity".into(),
        ));
    }

    if i64::from(fill.exchange_index) == i64::from(account.exchange_index) {
        Ok(true)
    } else if archived {
        Ok(false)
    } else {
        Err(KalshiHttpError::Parse("live fill shard mismatch".into()))
    }
}

pub(super) fn timestamp(value: &Field<jiff::Timestamp>) -> Result<UnixNanos, KalshiHttpError> {
    let Field::Value(value) = value else {
        return Err(KalshiHttpError::Parse("missing execution timestamp".into()));
    };

    let timestamp = try_datetime_to_unix_nanos(*value)
        .map_err(|_| KalshiHttpError::Parse("invalid execution timestamp".into()))?;

    if timestamp == UnixNanos::default() {
        return Err(KalshiHttpError::Parse("invalid execution timestamp".into()));
    }

    Ok(timestamp)
}

pub(super) async fn load_definition(
    http: &KalshiHttpClient,
    ticker: &str,
    ts_init: UnixNanos,
) -> anyhow::Result<BinaryOption> {
    let market = crate::providers::KalshiInstrumentProvider::load_market(http, ticker).await?;
    anyhow::ensure!(
        market.ticker == ticker,
        "requested market identity mismatch"
    );

    let event = http
        .get_event(
            &market.event_ticker,
            &crate::http::query::EventQuery {
                exclude_markets: Some(true),
                ..Default::default()
            },
        )
        .await?
        .event;

    let series = http.get_series(&event.series_ticker).await?.series;
    crate::providers::KalshiInstrumentProvider::parse(&market, &event, &series, ts_init)
}

pub(super) fn validate_definition(
    instrument: &BinaryOption,
    exchange_index: u32,
) -> anyhow::Result<()> {
    let shard = instrument
        .info
        .as_ref()
        .and_then(|info| info.get("market"))
        .and_then(|market| market.get("exchange_index"))
        .and_then(serde_json::Value::as_u64);
    anyhow::ensure!(
        shard == Some(u64::from(exchange_index)),
        "report instrument shard mismatch"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(Field::Value(7), None)]
    #[case(Field::Value(0), Some("subaccount mismatch"))]
    #[case(Field::Value(-1), Some("subaccount mismatch"))]
    #[case(Field::Missing, Some("missing"))]
    #[case(Field::Null, Some("missing"))]
    fn numbered_records_require_matching_account(
        #[case] identity: Field<i32>,
        #[case] error: Option<&str>,
    ) {
        let f: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/rest_responses.json")).unwrap();
        let mut order: Order = serde_json::from_value(f["order"]["order"].clone()).unwrap();
        let mut fill: Fill = serde_json::from_value(f["fills"]["fills"][0].clone()).unwrap();
        order.subaccount_number = identity.clone();
        fill.subaccount_number = identity;

        let account = AccountQuery {
            subaccount: 7,
            exchange_index: 3,
        };

        for (kind, result) in [
            ("order", validate_order_scope(&order, &account, false)),
            ("fill", validate_fill_scope(&fill, &account, false)),
        ] {
            match error {
                None => assert!(result.unwrap()),
                Some("missing") => assert_eq!(
                    result.unwrap_err().to_string(),
                    format!("parse error: missing {kind} subaccount identity")
                ),
                Some(_) => assert_eq!(
                    result.unwrap_err().to_string(),
                    format!("parse error: {kind} subaccount mismatch")
                ),
            }
        }
    }
}
