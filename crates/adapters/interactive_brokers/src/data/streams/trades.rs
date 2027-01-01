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
use crate::data::parse::TradeIdOccurrences;

pub(crate) async fn handle_tick_by_tick_quote_subscription(
    context: StreamContext,
    contract: ibapi::contracts::Contract,
) -> anyhow::Result<()> {
    log::debug!(
        "Starting tick-by-tick quote subscription for {}",
        context.instrument_id
    );

    run_stream(
        &context,
        |context| {
            let contract = contract.clone();
            Box::pin(async move {
                context
                    .client
                    .tick_by_tick(&contract)
                    .bid_ask(IgnoreSize::No)
                    .await
            })
        },
        move |subscription, context| {
            Box::pin(process_tick_by_tick_quote_stream(
                subscription,
                context.instrument_id,
                context.prices,
                context.size_precision,
                &context.data_sender,
                context.clock,
                &context.cancellation_token,
                context.monitor("quotes"),
            ))
        },
    )
    .await
}

async fn process_tick_by_tick_quote_stream<S>(
    subscription: &mut S,
    instrument_id: InstrumentId,
    prices: IbPriceConverter,
    size_precision: u8,
    data_sender: &EventSender<DataEvent>,
    clock: &'static AtomicTime,
    cancellation_token: &CancellationToken,
    monitor: SubscriptionMonitor,
) -> anyhow::Result<StreamAction>
where
    S: Stream<Item = Result<SubscriptionItem<ibapi::market_data::realtime::TickBidAsk>, Error>>
        + Unpin,
{
    process_items(
        subscription,
        "tick-by-tick quote",
        &instrument_id,
        cancellation_token,
        monitor,
        |bid_ask| {
            let (Some(bid), Some(ask)) = (bid_ask.bid(), bid_ask.ask()) else {
                log::debug!(
                    "Ignoring incomplete IB quote for {}: bid={}@{}, ask={}@{}",
                    instrument_id,
                    bid_ask.size_bid,
                    bid_ask.price_bid,
                    bid_ask.size_ask,
                    bid_ask.price_ask,
                );
                return Ok(true);
            };
            let quote_tick = parse_quote_tick(
                instrument_id,
                Some(bid.price),
                Some(ask.price),
                Some(bid.size),
                Some(ask.size),
                prices,
                size_precision,
                ib_timestamp_to_unix_nanos(&bid_ask.time),
                clock.get_time_ns(),
            );

            match quote_tick {
                Ok(quote_tick) => Ok(data_sender
                    .send(DataEvent::Data(Data::Quote(quote_tick)))
                    .is_ok()),
                Err(e) => {
                    log_tick_parse_error("quote", instrument_id, &e);
                    Ok(true)
                }
            }
        },
    )
    .await
}

pub(crate) async fn handle_trade_subscription(
    context: StreamContext,
    contract: ibapi::contracts::Contract,
) -> anyhow::Result<()> {
    log::debug!("Starting trade subscription for {}", context.instrument_id);

    run_stream(
        &context,
        |context| {
            let contract = contract.clone();
            Box::pin(async move {
                let builder = context.client.tick_by_tick(&contract);
                if context.stream_config.all_last_trades {
                    builder.all_last().await
                } else {
                    builder.last().await
                }
            })
        },
        |subscription, context| {
            Box::pin(process_trade_stream(
                subscription,
                context.instrument_id,
                context.prices,
                context.size_precision,
                &context.data_sender,
                context.clock,
                &context.cancellation_token,
                context.monitor("trades"),
            ))
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn process_trade_stream<S>(
    subscription: &mut S,
    instrument_id: InstrumentId,
    prices: IbPriceConverter,
    size_precision: u8,
    data_sender: &EventSender<DataEvent>,
    clock: &'static AtomicTime,
    cancellation_token: &CancellationToken,
    monitor: SubscriptionMonitor,
) -> anyhow::Result<StreamAction>
where
    S: Stream<Item = Result<SubscriptionItem<ibapi::market_data::realtime::TickLast>, Error>>
        + Unpin,
{
    let occurrences = parking_lot::Mutex::new(TradeIdOccurrences::default());
    // A reopened request can send a trade again, so the numbering starts over at its marker
    let mut items = futures_util::StreamExt::inspect(subscription, |item| {
        if matches!(
            item,
            Ok(SubscriptionItem::Gap(_) | SubscriptionItem::Notice(_))
        ) {
            *occurrences.lock() = TradeIdOccurrences::default();
        }
    });

    process_items(
        &mut items,
        "trade",
        &instrument_id,
        cancellation_token,
        monitor,
        |tick| {
            // IB sends a placeholder price with size 0 where nothing traded
            if !tick.size.is_finite() || tick.size <= 0.0 {
                log::debug!(
                    "Ignoring IB trade sentinel for {}: price={}, size={}",
                    instrument_id,
                    tick.price,
                    tick.size
                );
                return Ok(true);
            }

            match parse_trade_tick(
                instrument_id,
                tick.price,
                tick.size,
                prices,
                size_precision,
                ib_timestamp_to_unix_nanos(&tick.time),
                clock.get_time_ns(),
                None,
            ) {
                Ok(mut trade_tick) => {
                    occurrences.lock().number(&mut trade_tick);
                    Ok(data_sender
                        .send(DataEvent::Data(Data::Trade(trade_tick)))
                        .is_ok())
                }
                Err(e) => {
                    log_tick_parse_error("trade", instrument_id, &e);
                    Ok(true)
                }
            }
        },
    )
    .await
}
