// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
// -------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests;

use super::*;

trait IntoSubscriptionTick {
    fn into_subscription_item(self) -> SubscriptionItem<TickTypes>;
}

impl IntoSubscriptionTick for TickTypes {
    fn into_subscription_item(self) -> SubscriptionItem<TickTypes> {
        SubscriptionItem::Data(self)
    }
}

impl IntoSubscriptionTick for SubscriptionItem<TickTypes> {
    fn into_subscription_item(self) -> SubscriptionItem<TickTypes> {
        self
    }
}

pub(crate) async fn handle_quote_subscription(
    context: StreamContext,
    contract: ibapi::contracts::Contract,
    quote_cache: Arc<tokio::sync::Mutex<QuoteCache>>,
    ignore_size_updates: bool,
) -> anyhow::Result<()> {
    log::debug!("Starting quote subscription for {}", context.instrument_id);

    run_stream(
        &context,
        |context| {
            let contract = contract.clone();
            let quote_cache = Arc::clone(&quote_cache);
            Box::pin(async move {
                // Sides cached before an unsubscribe or a lost stream are stale for this stream
                quote_cache.lock().await.remove(&context.instrument_id);
                context
                    .client
                    .market_data(&contract)
                    .streaming()
                    .subscribe()
                    .await
            })
        },
        |subscription, context| {
            let quote_cache = Arc::clone(&quote_cache);
            Box::pin(async move {
                process_market_data_stream(
                    subscription,
                    context,
                    |tick_result, context| {
                        let quote_cache = Arc::clone(&quote_cache);
                        Box::pin(async move {
                            process_quote_tick_result(
                                tick_result,
                                context.instrument_id,
                                context.prices,
                                context.size_precision,
                                &context.data_sender,
                                &quote_cache,
                                context.clock,
                                ignore_size_updates,
                            )
                            .await
                        })
                    },
                    context.monitor("quotes"),
                )
                .await
            })
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)] // Stream state is supplied explicitly to the task.
pub(crate) async fn handle_option_greeks_subscription(
    context: StreamContext,
    contract: ibapi::contracts::Contract,
    option_greeks_cache: Arc<tokio::sync::Mutex<OptionGreeksCache>>,
) -> anyhow::Result<()> {
    log::debug!(
        "Starting option greeks subscription for {}",
        context.instrument_id
    );
    let right = contract.right;

    run_stream(
        &context,
        |context| {
            let contract = contract.clone();
            let option_greeks_cache = Arc::clone(&option_greeks_cache);
            Box::pin(async move {
                // Values cached from a lost stream are stale, and IB sends a computation's
                // greeks only once it has computed them, so they would merge into new ticks
                option_greeks_cache
                    .lock()
                    .await
                    .remove(&context.instrument_id);
                context
                    .client
                    .market_data(&contract)
                    .generic_ticks([GenericTick::OPTION_OPEN_INTEREST])
                    .streaming()
                    .subscribe()
                    .await
            })
        },
        |subscription, context| {
            let option_greeks_cache = Arc::clone(&option_greeks_cache);
            Box::pin(async move {
                process_market_data_stream(
                    subscription,
                    context,
                    |tick_result, context| {
                        let option_greeks_cache = Arc::clone(&option_greeks_cache);
                        Box::pin(async move {
                            process_option_greeks_tick_result(
                                tick_result,
                                context.instrument_id,
                                right,
                                &context.data_sender,
                                &option_greeks_cache,
                                context.clock,
                            )
                            .await
                        })
                    },
                    context.monitor("option_greeks"),
                )
                .await
            })
        },
    )
    .await
}

pub(crate) async fn handle_index_price_subscription(
    context: StreamContext,
    contract: ibapi::contracts::Contract,
) -> anyhow::Result<()> {
    log::debug!(
        "Starting index price subscription for {}",
        context.instrument_id
    );

    run_stream(
        &context,
        |context| {
            let contract = contract.clone();
            Box::pin(async move {
                context
                    .client
                    .market_data(&contract)
                    .streaming()
                    .subscribe()
                    .await
            })
        },
        move |subscription, context| {
            Box::pin(process_market_data_stream(
                subscription,
                context,
                move |tick_result, context| {
                    Box::pin(async move {
                        process_index_price_tick_result(
                            tick_result,
                            context.instrument_id,
                            context.prices,
                            &context.data_sender,
                            context.clock,
                        )
                        .await
                    })
                },
                context.monitor("index_prices"),
            ))
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn process_quote_tick_result<I, E>(
    tick_result: Result<I, E>,
    instrument_id: InstrumentId,
    prices: IbPriceConverter,
    size_precision: u8,
    data_sender: &EventSender<DataEvent>,
    quote_cache: &Arc<tokio::sync::Mutex<QuoteCache>>,
    clock: &'static AtomicTime,
    ignore_size_updates: bool,
) -> anyhow::Result<StreamAction>
where
    I: IntoSubscriptionTick,
    E: Display,
{
    match tick_result.map(IntoSubscriptionTick::into_subscription_item) {
        Ok(SubscriptionItem::Notice(notice)) => {
            log::debug!(
                "IB notice for {}: {} - {}",
                instrument_id,
                notice.code,
                notice.message
            );

            Ok(StreamAction::Continue)
        }
        Ok(SubscriptionItem::Gap(gap)) => {
            log::debug!("IB gap for {instrument_id}: {gap}");

            Ok(StreamAction::Continue)
        }
        Ok(SubscriptionItem::Data(TickTypes::SnapshotEnd)) => {
            log::debug!("Snapshot end received for {instrument_id}");
            Ok(StreamAction::Continue)
        }
        Ok(SubscriptionItem::Data(tick)) => {
            let ts = clock.get_time_ns();
            let mut cache = quote_cache.lock().await;
            let (quote, pre_open) = match tick {
                TickTypes::Price(price) => {
                    let quote = update_quote_from_price_tick(
                        &mut cache,
                        instrument_id,
                        &price,
                        prices,
                        size_precision,
                        ts,
                        ts,
                    );
                    let pre_open = cache.update_pre_open(instrument_id, price.attributes.pre_open);
                    (quote, pre_open)
                }
                TickTypes::PriceSize(price_size) => {
                    let quote = update_quote_from_price_size_tick(
                        &mut cache,
                        instrument_id,
                        &price_size,
                        prices,
                        size_precision,
                        ts,
                        ts,
                    );
                    let pre_open =
                        cache.update_pre_open(instrument_id, price_size.attributes.pre_open);
                    (quote, pre_open)
                }
                TickTypes::Size(size) => {
                    let quote = update_quote_from_size_tick(
                        &mut cache,
                        instrument_id,
                        &size,
                        prices,
                        size_precision,
                        ts,
                        ts,
                        ignore_size_updates,
                    );
                    (quote, None)
                }
                _ => (None, None),
            };
            let holding = cache.is_holding_cross(instrument_id);
            drop(cache);

            if matches!(
                send_pre_open_status(pre_open, instrument_id, ts, data_sender),
                StreamAction::Stop
            ) {
                return Ok(StreamAction::Stop);
            }

            if holding {
                return Ok(StreamAction::ContinueWithoutActivity);
            }

            Ok(send_quote_tick(quote, data_sender, instrument_id))
        }
        Err(e) => anyhow::bail!("Subscription error: {e}"),
    }
}

async fn process_option_greeks_tick_result<I, E>(
    tick_result: Result<I, E>,
    instrument_id: InstrumentId,
    right: Option<OptionRight>,
    data_sender: &EventSender<DataEvent>,
    option_greeks_cache: &Arc<tokio::sync::Mutex<OptionGreeksCache>>,
    clock: &'static AtomicTime,
) -> anyhow::Result<StreamAction>
where
    I: IntoSubscriptionTick,
    E: Display,
{
    match tick_result.map(IntoSubscriptionTick::into_subscription_item) {
        Ok(SubscriptionItem::Data(TickTypes::OptionComputation(computation))) => {
            let ts_event = clock.get_time_ns();
            let ts_init = ts_event;

            let greeks = {
                let mut cache = option_greeks_cache.lock().await;
                cache.update_from_computation(instrument_id, &computation, ts_event, ts_init)
            };

            Ok(send_option_greeks(greeks, data_sender, instrument_id))
        }
        Ok(SubscriptionItem::Data(TickTypes::Generic(TickGeneric { tick_type, value }))) => {
            process_option_open_interest_tick(
                instrument_id,
                tick_type,
                value,
                right,
                data_sender,
                option_greeks_cache,
                clock,
            )
            .await
        }
        Ok(SubscriptionItem::Data(TickTypes::Size(TickSize { tick_type, size }))) => {
            process_option_open_interest_tick(
                instrument_id,
                tick_type,
                size,
                right,
                data_sender,
                option_greeks_cache,
                clock,
            )
            .await
        }
        Ok(SubscriptionItem::Notice(notice)) => {
            log::debug!(
                "IB option greeks notice for {}: {} - {}",
                instrument_id,
                notice.code,
                notice.message
            );

            Ok(StreamAction::Continue)
        }
        Ok(SubscriptionItem::Gap(gap)) => {
            log::debug!("IB option greeks gap for {instrument_id}: {gap}");

            Ok(StreamAction::Continue)
        }
        Ok(SubscriptionItem::Data(TickTypes::SnapshotEnd)) => {
            log::debug!("Option greeks snapshot end received for {instrument_id}");
            Ok(StreamAction::Continue)
        }
        Ok(SubscriptionItem::Data(_)) => Ok(StreamAction::Continue),
        Err(e) => anyhow::bail!("Subscription error: {e}"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_index_price_tick_result<I, E>(
    tick_result: Result<I, E>,
    instrument_id: InstrumentId,
    prices: IbPriceConverter,
    data_sender: &EventSender<DataEvent>,
    clock: &'static AtomicTime,
) -> anyhow::Result<StreamAction>
where
    I: IntoSubscriptionTick,
    E: Display,
{
    match tick_result.map(IntoSubscriptionTick::into_subscription_item) {
        // An index's last price is a value even with its market closed, never a placeholder;
        // delayed data sends it as DelayedLast
        Ok(SubscriptionItem::Data(
            TickTypes::Price(TickPrice {
                tick_type: TickType::Last | TickType::DelayedLast,
                price,
                ..
            })
            | TickTypes::PriceSize(TickPriceSize {
                price_tick_type: TickType::Last | TickType::DelayedLast,
                price,
                ..
            }),
        )) => {
            let ts_event = clock.get_time_ns();
            let ts_init = ts_event;
            let index_price = parse_index_price(instrument_id, price, prices, ts_event, ts_init)?;

            if data_sender
                .send(DataEvent::Data(Data::IndexPrice(index_price)))
                .is_err()
            {
                return Ok(StreamAction::Stop);
            }

            Ok(StreamAction::Continue)
        }
        Ok(SubscriptionItem::Notice(_) | SubscriptionItem::Gap(_)) => Ok(StreamAction::Continue),
        Ok(SubscriptionItem::Data(_)) => Ok(StreamAction::Continue),
        Err(e) => anyhow::bail!("Subscription error: {e}"),
    }
}

fn update_quote_from_price_tick(
    cache: &mut QuoteCache,
    instrument_id: InstrumentId,
    price: &TickPrice,
    prices: IbPriceConverter,
    size_precision: u8,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> Option<QuoteTick> {
    let side = price_tick_side(price.tick_type)?;
    cache.update_price(
        instrument_id,
        side,
        price.price,
        None,
        prices,
        size_precision,
        ts_event,
        ts_init,
    )
}

#[allow(clippy::too_many_arguments)]
fn update_quote_from_size_tick(
    cache: &mut QuoteCache,
    instrument_id: InstrumentId,
    size: &TickSize,
    prices: IbPriceConverter,
    size_precision: u8,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    ignore_size_updates: bool,
) -> Option<QuoteTick> {
    let side = match size.tick_type {
        TickType::BidSize | TickType::DelayedBidSize => OrderSide::Buy,
        TickType::AskSize | TickType::DelayedAskSize => OrderSide::Sell,
        _ => return None,
    };
    cache.update_size(
        instrument_id,
        side,
        size.size,
        prices,
        size_precision,
        ts_event,
        ts_init,
        ignore_size_updates,
    )
}

#[allow(clippy::too_many_arguments)]
fn update_quote_from_price_size_tick(
    cache: &mut QuoteCache,
    instrument_id: InstrumentId,
    price_size: &TickPriceSize,
    prices: IbPriceConverter,
    size_precision: u8,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> Option<QuoteTick> {
    let side = price_tick_side(price_size.price_tick_type)?;
    cache.update_price(
        instrument_id,
        side,
        price_size.price,
        Some(price_size.size),
        prices,
        size_precision,
        ts_event,
        ts_init,
    )
}

// The quote side a bid or ask price tick updates
fn price_tick_side(tick_type: TickType) -> Option<OrderSide> {
    match tick_type {
        TickType::Bid | TickType::DelayedBid => Some(OrderSide::Buy),
        TickType::Ask | TickType::DelayedAsk => Some(OrderSide::Sell),
        _ => None,
    }
}

fn send_quote_tick(
    quote: Option<QuoteTick>,
    data_sender: &EventSender<DataEvent>,
    instrument_id: InstrumentId,
) -> StreamAction {
    if let Some(quote_tick) = quote
        && data_sender
            .send(DataEvent::Data(Data::Quote(quote_tick)))
            .is_err()
    {
        log::warn!("Data channel closed, stopping subscription for {instrument_id}");
        return StreamAction::Stop;
    }

    StreamAction::Continue
}

// IB does not tell a halt from a scheduled pre-open: both set the `preOpen` attribute
fn send_pre_open_status(
    pre_open: Option<bool>,
    instrument_id: InstrumentId,
    ts_event: UnixNanos,
    data_sender: &EventSender<DataEvent>,
) -> StreamAction {
    let Some(pre_open) = pre_open else {
        return StreamAction::Continue;
    };
    let action = if pre_open {
        MarketStatusAction::PreOpen
    } else {
        MarketStatusAction::Trading
    };
    let status = InstrumentStatus::new(
        instrument_id,
        action,
        ts_event,
        ts_event,
        None,
        None,
        Some(!pre_open),
        None,
        None,
    );

    if data_sender
        .send(DataEvent::Data(Data::InstrumentStatus(status)))
        .is_err()
    {
        log::warn!("Data channel closed, stopping subscription for {instrument_id}");
        return StreamAction::Stop;
    }

    StreamAction::Continue
}

fn send_option_greeks(
    greeks: Option<OptionGreeks>,
    data_sender: &EventSender<DataEvent>,
    instrument_id: InstrumentId,
) -> StreamAction {
    if let Some(option_greeks) = greeks
        && data_sender
            .send(DataEvent::Data(Data::OptionGreeks(option_greeks)))
            .is_err()
    {
        log::warn!("Data channel closed, stopping option greeks subscription for {instrument_id}");
        return StreamAction::Stop;
    }

    StreamAction::Continue
}

async fn process_option_open_interest_tick(
    instrument_id: InstrumentId,
    tick_type: TickType,
    value: f64,
    right: Option<OptionRight>,
    data_sender: &EventSender<DataEvent>,
    option_greeks_cache: &Arc<tokio::sync::Mutex<OptionGreeksCache>>,
    clock: &'static AtomicTime,
) -> anyhow::Result<StreamAction> {
    let Some(open_interest) = parse_option_open_interest(&tick_type, value, right) else {
        return Ok(StreamAction::Continue);
    };

    let ts_event = clock.get_time_ns();
    let ts_init = ts_event;

    let greeks = {
        let mut cache = option_greeks_cache.lock().await;
        cache.update_open_interest(instrument_id, open_interest, ts_event, ts_init)
    };

    Ok(send_option_greeks(greeks, data_sender, instrument_id))
}
