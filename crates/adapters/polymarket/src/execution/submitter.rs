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

//! HTTP order submission and cancellation facade for the Polymarket execution client.
//!
//! Accepts Nautilus-native types, handles conversion to Polymarket types,
//! order building, signing, and HTTP posting.
//!
//! Uses [`RetryManager`] from `nautilus-network` with exponential backoff for
//! transient HTTP failures (timeouts, 5xx, rate limits).
//!
//! The retry manager runs without a per-attempt operation timeout, so a local rate-limit wait
//! cannot consume one; the CLOB HTTP client timeout bounds each request once it is sent. The
//! retry budget (`max_elapsed_ms`) also bounds local waits, and a request whose wait cannot end
//! within it fails as not sent. A command fails as not sent only when none of its requests
//! reached the HTTP client, or when every attempt that did was definitively rejected.

use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use nautilus_model::{
    enums::{OrderSide, TimeInForce},
    events::OrderDeniedReason,
    identifiers::VenueOrderId,
    types::{Price, Quantity},
};
use nautilus_network::retry::{RetryConfig, RetryError, RetryManager};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use thiserror::Error;

use super::{
    collateral::CollateralLocks,
    order_builder::{PolymarketOrderBuilder, signed_base_quantity},
    parse::{
        InvalidMarketPriceError, calculate_market_price, market_buy_fee_fraction_bound,
        parse_balance_allowance, shrink_market_buy_principal,
    },
    reports::{fetch_collateral_balance, get_pusd_currency},
    settlement::SettlementRegistry,
    types::{LimitOrderSubmitRequest, SignedLimitOrderSubmission},
};
use crate::{
    common::{
        consts::POLYMARKET_PRICE_PRECISION,
        enums::{PolymarketOrderSide, PolymarketOrderType, PolymarketSignatureType},
    },
    http::{
        clob::{PolymarketClobHttpClient, TradingDispatch},
        error::{Error, Result as HttpResult, sanitize_error_text, standalone_ioc_submit_error},
        models::{ClobBookLevel, ClobMarketOrderBook, PolymarketOpenOrder, PolymarketOrder},
        query::{CancelMarketOrdersParams, CancelResponse, OrderResponse},
    },
    signing::eip712::OrderSigningContext,
};

#[derive(Clone, Debug)]
pub(crate) struct MarketOrderSubmitResult {
    pub response: OrderResponse,
    pub expected_base_qty: Decimal,
    pub expected_venue_order_id: VenueOrderId,
}

#[derive(Clone, Debug, Error)]
#[error("submit outcome unknown for {expected_venue_order_id}: {reason}")]
pub(crate) struct UnknownSubmitError {
    pub reason: String,
    pub expected_venue_order_id: VenueOrderId,
    pub expected_base_qty: Decimal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SubmitResponseOutcome {
    Accepted,
    Rejected,
    Unknown,
}

/// HTTP order submission and cancellation facade.
///
/// Provides a clean API accepting Nautilus-native types, internally handling:
/// - Side/TIF conversion to Polymarket types
/// - Order building and EIP-712 signing (via [`PolymarketOrderBuilder`])
/// - HTTP posting to the CLOB API with automatic retry on transient failures
///
/// Fees are set by the protocol at match time in CLOB V2 (no longer embedded
/// in the signed order), so the submitter does not pre-fetch fee rates.
#[derive(Clone, Debug)]
pub(crate) struct OrderSubmitter {
    http_client: PolymarketClobHttpClient,
    order_builder: Arc<PolymarketOrderBuilder>,
    retry_manager: Arc<RetryManager<Error>>,
    max_elapsed: Option<Duration>,
    settlement: Arc<SettlementRegistry>,
}

impl OrderSubmitter {
    pub(crate) fn new(
        http_client: PolymarketClobHttpClient,
        order_builder: Arc<PolymarketOrderBuilder>,
        mut retry_config: RetryConfig,
        settlement: Arc<SettlementRegistry>,
    ) -> Self {
        // Local rate-limit waits run inside each attempt, so an attempt timeout would cut them
        retry_config.operation_timeout_ms = None;

        Self {
            http_client,
            order_builder,
            max_elapsed: retry_config.max_elapsed_ms.map(Duration::from_millis),
            retry_manager: Arc::new(RetryManager::new(retry_config)),
            settlement,
        }
    }

    async fn fetch_market_book(&self, token_id: &str) -> anyhow::Result<ClobMarketOrderBook> {
        self.http_client
            .get_market_order_book(token_id)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to fetch order book: {e}"))
    }

    pub(super) async fn prepare_market_buy(
        &self,
        token_id: &str,
        amount: Decimal,
        fee_rate: Decimal,
        fee_exponent: Decimal,
        signature_type: PolymarketSignatureType,
        collateral_locks: &Mutex<CollateralLocks>,
    ) -> anyhow::Result<MarketOrderPlan> {
        for _ in 0..2 {
            let book = self.fetch_market_book(token_id).await?;

            let (generation, mut confirmed) = {
                let locks = collateral_locks.lock();

                (
                    locks.balance_generation(),
                    locks.confirmed_spend(&self.settlement),
                )
            };

            let balance =
                fetch_collateral_balance(&self.http_client, signature_type, !confirmed.is_empty())
                    .await
                    .context("Failed to fetch pUSD balance for fee adjustment")?;
            let total = parse_balance_allowance(balance, get_pusd_currency())?.total;

            let available = {
                let locks = collateral_locks.lock();
                if locks.balance_generation() != generation {
                    continue;
                }

                let view = self.settlement.confirmed_fills();
                confirmed.retain(|trade_id| view.contains(trade_id));
                locks.available_for_market_buy(total, &confirmed)?
            };

            return plan_market_order(
                &book,
                OrderSide::Buy,
                amount,
                Some(available),
                fee_rate,
                fee_exponent,
            );
        }

        anyhow::bail!("Polymarket collateral changed while preparing the market order")
    }

    pub(super) async fn prepare_market_sell(
        &self,
        token_id: &str,
        amount: Decimal,
    ) -> anyhow::Result<MarketOrderPlan> {
        let book = self.fetch_market_book(token_id).await?;
        plan_market_order(
            &book,
            OrderSide::Sell,
            amount,
            None,
            Decimal::ZERO,
            Decimal::ONE,
        )
    }

    /// Signs a market order from a plan computed against one book snapshot.
    ///
    /// The submission carries the signed base quantity. For BUY this is derived from the
    /// signed `taker_amount` so quote-to-base conversion matches what the venue
    /// can fill at the signed cap, not the multi-level book walk total.
    pub(super) fn sign_market_order_plan(
        &self,
        token_id: &str,
        side: OrderSide,
        time_in_force: TimeInForce,
        signing_context: OrderSigningContext,
        plan: &MarketOrderPlan,
    ) -> anyhow::Result<SignedMarketOrderSubmission> {
        let poly_side = PolymarketOrderSide::from(side);
        let order_type = PolymarketOrderType::from_market_time_in_force(time_in_force)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let poly_order = self
            .order_builder
            .build_market_order_with_context(
                token_id,
                poly_side,
                plan.price,
                plan.signed_amount,
                signing_context,
                plan.tick_decimals,
            )
            .map_err(|e| anyhow::anyhow!("Failed to build market order: {e}"))?;

        // Wire amounts are mantissas at USDC_DECIMALS (10^6) scale. The share-denominated leg is
        // the exact base quantity signed for the venue: takerAmount for BUY and makerAmount for
        // SELL. Market SELL signing truncates shares to two decimal places.
        let signed_base_qty =
            signed_base_quantity(poly_order.maker_amount, poly_order.taker_amount, poly_side);
        let expected_venue_order_id = self
            .order_builder
            .expected_order_id_with_context(&poly_order, signing_context)?;
        Ok(SignedMarketOrderSubmission {
            order: poly_order,
            order_type,
            expected_base_qty: signed_base_qty,
            expected_venue_order_id,
        })
    }

    pub(crate) async fn post_market_order_submission(
        &self,
        submission: SignedMarketOrderSubmission,
    ) -> anyhow::Result<MarketOrderSubmitResult> {
        let SignedMarketOrderSubmission {
            order: poly_order,
            order_type,
            expected_base_qty: signed_base_qty,
            expected_venue_order_id,
        } = submission;
        let time_in_force = TimeInForce::from(order_type);
        self.settlement
            .note_order_submitted(expected_venue_order_id);

        let http_client = self.http_client.clone();
        let saw_unknown_outcome = Arc::new(AtomicBool::new(false));
        let dispatch = self.start_dispatch();

        let response = match self
            .retry_manager
            .invocation(
                "submit_market_order",
                || {
                    let http_client = http_client.clone();
                    let poly_order = poly_order.clone();
                    let saw_unknown_outcome = saw_unknown_outcome.clone();
                    let dispatch = &dispatch;

                    async move {
                        let result = http_client
                            .post_order_guarded(
                                &poly_order,
                                order_type,
                                false,
                                Error::from_status_code,
                                || self.ensure_submission_allowed(),
                                dispatch,
                            )
                            .await;

                        if result.as_ref().is_err_and(Error::is_submit_outcome_unknown) {
                            saw_unknown_outcome.store(true, Ordering::Release);
                        }

                        result
                    }
                },
                |e| e.is_retryable(),
                |e| submit_retry_error(e, &saw_unknown_outcome, dispatch.dispatched()),
            )
            .retry_delay(&Error::retry_after)
            .execute()
            .await
        {
            Ok(response) => {
                let earlier_attempt_unknown = saw_unknown_outcome.load(Ordering::Acquire);

                if submit_response_is_unknown(
                    &response,
                    expected_venue_order_id,
                    time_in_force,
                    earlier_attempt_unknown,
                ) {
                    return Err(UnknownSubmitError {
                        reason: submit_response_unknown_reason(
                            &response,
                            earlier_attempt_unknown,
                            expected_venue_order_id,
                        ),
                        expected_venue_order_id,
                        expected_base_qty: signed_base_qty,
                    }
                    .into());
                }

                response
            }
            Err(e)
                if submit_outcome_is_unknown(&e, saw_unknown_outcome.load(Ordering::Acquire)) =>
            {
                return Err(UnknownSubmitError {
                    reason: e.to_string(),
                    expected_venue_order_id,
                    expected_base_qty: signed_base_qty,
                }
                .into());
            }
            Err(e) => return Err(e.into()),
        };

        Ok(MarketOrderSubmitResult {
            response,
            expected_base_qty: signed_base_qty,
            expected_venue_order_id,
        })
    }

    /// Cancels a single order with retry on transient failures.
    pub(crate) async fn cancel_order(&self, venue_order_id: &str) -> HttpResult<CancelResponse> {
        let http_client = self.http_client.clone();
        let order_id = venue_order_id.to_string();
        let saw_unknown_outcome = AtomicBool::new(false);
        let dispatch = self.start_dispatch();

        self.retry_manager
            .invocation(
                "cancel_order",
                || {
                    let http_client = http_client.clone();
                    let order_id = order_id.clone();
                    let saw_unknown_outcome = &saw_unknown_outcome;
                    let dispatch = &dispatch;
                    async move {
                        let result = http_client.cancel_order_tracked(&order_id, dispatch).await;
                        if result.as_ref().is_err_and(Error::is_submit_outcome_unknown) {
                            saw_unknown_outcome.store(true, Ordering::Release);
                        }

                        result
                    }
                },
                |e| e.is_retryable(),
                |e| retry_error(&e, dispatch.dispatched()),
            )
            .retry_delay(&Error::retry_after)
            .execute()
            .await
            .map_err(|e| cancel_failure(e, saw_unknown_outcome.load(Ordering::Acquire)))
            .inspect(|response| self.settlement.note_rest_cancellations(&response.canceled))
    }

    /// Cancels all orders for one outcome token with retry on transient failures.
    pub(crate) async fn cancel_market_orders(&self, asset_id: &str) -> HttpResult<CancelResponse> {
        let http_client = self.http_client.clone();
        let asset_id = asset_id.to_string();
        let saw_unknown_outcome = AtomicBool::new(false);
        let dispatch = self.start_dispatch();

        self.retry_manager
            .invocation(
                "cancel_market_orders",
                || {
                    let http_client = http_client.clone();
                    let asset_id = asset_id.clone();
                    let saw_unknown_outcome = &saw_unknown_outcome;
                    let dispatch = &dispatch;

                    async move {
                        let params = CancelMarketOrdersParams {
                            market: None,
                            asset_id: Some(asset_id),
                        };

                        let result = http_client
                            .cancel_market_orders_tracked(params, dispatch)
                            .await;

                        if result.as_ref().is_err_and(Error::is_submit_outcome_unknown) {
                            saw_unknown_outcome.store(true, Ordering::Release);
                        }

                        result
                    }
                },
                |e| e.is_retryable(),
                |e| retry_error(&e, dispatch.dispatched()),
            )
            .retry_delay(&Error::retry_after)
            .execute()
            .await
            .map_err(|e| cancel_failure(e, saw_unknown_outcome.load(Ordering::Acquire)))
            .inspect(|response| self.settlement.note_rest_cancellations(&response.canceled))
    }

    /// Cancels multiple orders with retry on transient failures.
    pub(super) async fn cancel_orders(
        &self,
        venue_order_ids: &[&str],
    ) -> Result<CancelResponse, CancelOrdersError> {
        let order_ids: Vec<String> = venue_order_ids.iter().map(|s| s.to_string()).collect();
        if order_ids.is_empty() {
            return self
                .cancel_orders_chunk(&order_ids)
                .await
                .0
                .map_err(|e| CancelOrdersError {
                    response: Box::default(),
                    error: e,
                    failed_range: 0..0,
                    attempted_end: 0,
                });
        }

        let mut response = CancelResponse::default();
        let mut offset = 0;
        let mut attempted_end = 0;

        while offset < order_ids.len() {
            let limit = self.http_client.cancel_batch_limit().await;
            let end = offset.saturating_add(limit).min(order_ids.len());
            let (result, attempted) = self.cancel_orders_chunk(&order_ids[offset..end]).await;
            if attempted {
                attempted_end = attempted_end.max(end);
            }

            match result {
                Ok(chunk_response) => {
                    response.merge(chunk_response);
                    offset = end;
                }
                Err(e @ Error::BurstExceeded { .. }) => {
                    log::warn!("Cancellation batch limit changed, reselecting chunk: {e}");
                }
                Err(e) => {
                    return Err(CancelOrdersError {
                        response: Box::new(response),
                        error: e,
                        failed_range: offset..end,
                        attempted_end,
                    });
                }
            }
        }

        Ok(response)
    }

    async fn cancel_orders_chunk(
        &self,
        order_ids: &[String],
    ) -> (HttpResult<CancelResponse>, bool) {
        let http_client = self.http_client.clone();
        let order_ids = order_ids.to_vec();
        let saw_unknown_outcome = AtomicBool::new(false);
        let dispatch = self.start_dispatch();

        let result = self
            .retry_manager
            .invocation(
                "cancel_orders",
                || {
                    let http_client = http_client.clone();
                    let order_ids = order_ids.clone();
                    let saw_unknown_outcome = &saw_unknown_outcome;
                    let dispatch = &dispatch;

                    async move {
                        let refs: Vec<&str> = order_ids.iter().map(String::as_str).collect();
                        let result = http_client.cancel_orders_tracked(&refs, dispatch).await;
                        if result.as_ref().is_err_and(Error::is_submit_outcome_unknown) {
                            saw_unknown_outcome.store(true, Ordering::Release);
                        }

                        result
                    }
                },
                |e| e.is_retryable(),
                |e| retry_error(&e, dispatch.dispatched()),
            )
            .retry_delay(&Error::retry_after)
            .execute()
            .await
            .map_err(|e| match e {
                // The caller cancels the same orders again in a smaller chunk
                Error::BurstExceeded { .. } => e,
                e => cancel_failure(e, saw_unknown_outcome.load(Ordering::Acquire)),
            })
            .inspect(|response| self.settlement.note_rest_cancellations(&response.canceled));

        (result, dispatch.dispatched())
    }

    /// Fetches a single order by its venue order ID from the CLOB REST API.
    ///
    /// Returns `Ok(None)` if the API returns an empty or `null` body (order not found / settled).
    pub(crate) async fn get_order(
        &self,
        order_id: &str,
    ) -> anyhow::Result<Option<PolymarketOpenOrder>> {
        let http_client = self.http_client.clone();
        let oid = order_id.to_string();

        self.retry_manager
            .invocation(
                "get_order",
                || {
                    let http_client = http_client.clone();
                    let oid = oid.clone();
                    async move { http_client.get_order_optional(&oid).await }
                },
                |e| e.is_retryable(),
                |e| Error::transport(e.to_string()),
            )
            .retry_delay(&Error::retry_after)
            .execute()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to fetch order status: {e}"))
    }

    pub(crate) fn prepare_limit_order_submission(
        &self,
        request: &LimitOrderSubmitRequest,
    ) -> anyhow::Result<SignedLimitOrderSubmission> {
        let order_type = PolymarketOrderType::try_from(request.time_in_force)
            .map_err(|e| anyhow::anyhow!("Unsupported time in force: {e}"))?;
        let side = PolymarketOrderSide::from(request.side);

        let order = if request.quote_quantity {
            anyhow::ensure!(
                side == PolymarketOrderSide::Buy,
                OrderDeniedReason::unsupported_quote_quantity()
            );
            self.order_builder.build_limit_order_from_collateral(
                &request.token_id,
                request.price.as_decimal(),
                request.quantity.as_decimal(),
                request.expire_time,
                request.signing_context,
                request.tick_decimals,
            )
        } else {
            self.order_builder.build_limit_order_with_context(
                &request.token_id,
                side,
                request.price.as_decimal(),
                request.quantity.as_decimal(),
                order_type,
                request.expire_time,
                request.signing_context,
                request.tick_decimals,
            )
        }
        .map_err(|e| anyhow::anyhow!("{e}"))?;

        let signed_base_qty = signed_base_quantity(order.maker_amount, order.taker_amount, side);

        let expected_base_qty =
            Quantity::from_decimal_dp(signed_base_qty, request.size_precision).map_err(|e| {
                anyhow::anyhow!(
                    "Signed limit order share quantity {signed_base_qty} is invalid at instrument size precision {}: {e}",
                    request.size_precision,
                )
            })?;

        anyhow::ensure!(
            expected_base_qty.as_decimal() == signed_base_qty,
            "Signed limit order share quantity {signed_base_qty} cannot be represented exactly at instrument size precision {}",
            request.size_precision,
        );

        let expected_venue_order_id = self
            .order_builder
            .expected_order_id_with_context(&order, request.signing_context)?;
        self.settlement
            .note_order_submitted(expected_venue_order_id);

        Ok(SignedLimitOrderSubmission {
            order,
            order_type,
            post_only: request.post_only,
            expected_venue_order_id,
            expected_base_qty,
        })
    }

    pub(crate) async fn post_limit_order_submission(
        &self,
        submission: SignedLimitOrderSubmission,
        standalone: bool,
    ) -> crate::http::error::Result<OrderResponse> {
        let http_client = self.http_client.clone();
        let saw_unknown_outcome = Arc::new(AtomicBool::new(false));
        let dispatch = self.start_dispatch();

        let classify_error = if standalone
            && submission.order_type == PolymarketOrderType::FAK
            && !submission.post_only
        {
            standalone_ioc_submit_error
        } else {
            Error::from_status_code
        };

        let result = self
            .retry_manager
            .invocation(
                "submit_limit_order",
                || {
                    let http_client = http_client.clone();
                    let submission = submission.clone();
                    let saw_unknown_outcome = saw_unknown_outcome.clone();
                    let dispatch = &dispatch;

                    async move {
                        let result = http_client
                            .post_order_guarded(
                                &submission.order,
                                submission.order_type,
                                submission.post_only,
                                classify_error,
                                || self.ensure_submission_allowed(),
                                dispatch,
                            )
                            .await;

                        if result.as_ref().is_err_and(Error::is_submit_outcome_unknown) {
                            saw_unknown_outcome.store(true, Ordering::Release);
                        }

                        result
                    }
                },
                |e| e.is_retryable(),
                |e| submit_retry_error(e, &saw_unknown_outcome, dispatch.dispatched()),
            )
            .retry_delay(&Error::retry_after)
            .execute()
            .await;

        match result {
            Ok(response) => {
                let time_in_force = TimeInForce::from(submission.order_type);
                let earlier_attempt_unknown = saw_unknown_outcome.load(Ordering::Acquire);

                if submit_response_is_unknown(
                    &response,
                    submission.expected_venue_order_id,
                    time_in_force,
                    earlier_attempt_unknown,
                ) {
                    Err(Error::decode(submit_response_unknown_reason(
                        &response,
                        earlier_attempt_unknown,
                        submission.expected_venue_order_id,
                    )))
                } else {
                    Ok(response)
                }
            }
            Err(e) if saw_unknown_outcome.load(Ordering::Acquire) => Err(Error::transport(
                format!("submit outcome unknown after an earlier attempt: {e}"),
            )),
            result => result,
        }
    }

    pub(crate) async fn post_limit_order_submissions(
        &self,
        submissions: Vec<SignedLimitOrderSubmission>,
    ) -> crate::http::error::Result<Vec<OrderResponse>> {
        let order_refs: Vec<(&PolymarketOrder, PolymarketOrderType, bool)> = submissions
            .iter()
            .map(|submission| {
                (
                    &submission.order,
                    submission.order_type,
                    submission.post_only,
                )
            })
            .collect();

        // Do not retry batch submits automatically.
        // A transport timeout can race with server-side acceptance and resubmit
        // the whole batch without an idempotency key we can verify here.
        let dispatch = self.start_dispatch();
        self.http_client
            .post_orders_guarded(&order_refs, || self.ensure_submission_allowed(), &dispatch)
            .await
    }

    fn ensure_submission_allowed(&self) -> HttpResult<()> {
        self.settlement
            .ensure_submission_allowed()
            .map_err(|e| Error::bad_request(e.to_string()))
    }

    fn start_dispatch(&self) -> TradingDispatch {
        let deadline = self
            .max_elapsed
            .and_then(|max_elapsed| tokio::time::Instant::now().checked_add(max_elapsed));
        TradingDispatch::new(deadline)
    }
}

#[derive(Debug, Error)]
#[error("cancel chunk {failed_range:?} failed")]
pub(super) struct CancelOrdersError {
    pub(super) response: Box<CancelResponse>,
    #[source]
    pub(super) error: Error,
    pub(super) failed_range: Range<usize>,
    pub(super) attempted_end: usize,
}

#[derive(Debug)]
pub(crate) struct SignedMarketOrderSubmission {
    order: PolymarketOrder,
    order_type: PolymarketOrderType,
    expected_base_qty: Decimal,
    expected_venue_order_id: VenueOrderId,
}

#[derive(Debug)]
pub(super) struct MarketOrderPlan {
    price: Decimal,
    signed_amount: Decimal,
    tick_decimals: u32,
}

fn plan_market_order(
    book: &ClobMarketOrderBook,
    side: OrderSide,
    amount: Decimal,
    available: Option<Decimal>,
    fee_rate: Decimal,
    fee_exponent: Decimal,
) -> anyhow::Result<MarketOrderPlan> {
    let Some(tick) = book.tick_size else {
        anyhow::bail!("market book is missing tick_size");
    };

    let tick_decimals = book_tick_decimals(tick)?;

    let tick_size = Price::from_decimal_dp(tick, POLYMARKET_PRICE_PRECISION).map_err(|e| {
        anyhow::anyhow!("book tick {tick} is not representable at price precision {POLYMARKET_PRICE_PRECISION}: {e}")
    })?;

    let poly_side = PolymarketOrderSide::from(side);
    let levels = match poly_side {
        PolymarketOrderSide::Buy => &book.asks,
        PolymarketOrderSide::Sell => &book.bids,
    };

    let mut price = crossing_price(levels, amount, poly_side, tick_size, tick_decimals)?;
    let mut signed_amount = amount;

    if poly_side == PolymarketOrderSide::Buy
        && let Some(available) = available
    {
        let fraction = market_buy_fee_fraction_bound(fee_rate, fee_exponent, tick, price)?;
        signed_amount = shrink_market_buy_principal(amount, available, fraction)?;
        if signed_amount != amount {
            price = crossing_price(levels, signed_amount, poly_side, tick_size, tick_decimals)?;
        }
    }

    Ok(MarketOrderPlan {
        price,
        signed_amount,
        tick_decimals,
    })
}

fn book_tick_decimals(tick: Decimal) -> anyhow::Result<u32> {
    anyhow::ensure!(
        tick > Decimal::ZERO && tick < Decimal::ONE,
        "book tick {tick} must be in (0, 1)"
    );
    let scale = tick.normalize().scale();
    anyhow::ensure!(
        (1..=u32::from(POLYMARKET_PRICE_PRECISION)).contains(&scale),
        "book tick {tick} is not representable at price precision {POLYMARKET_PRICE_PRECISION}"
    );
    Ok(scale)
}

fn crossing_price(
    levels: &[ClobBookLevel],
    amount: Decimal,
    side: PolymarketOrderSide,
    tick_size: Price,
    tick_decimals: u32,
) -> anyhow::Result<Decimal> {
    let walked = calculate_market_price(levels, amount, side).map_err(|e| {
        let message = format!("Market price calculation failed: {e}");
        e.context(message)
    })?;

    PolymarketOrderBuilder::normalize_market_price(walked.crossing_price, tick_size, tick_decimals)
        .map_err(InvalidMarketPriceError)
        .map_err(Into::into)
}

fn submit_outcome_is_unknown(error: &Error, earlier_attempt_unknown: bool) -> bool {
    error.is_submit_outcome_unknown() || earlier_attempt_unknown
}

pub(super) fn submit_response_outcome(
    response: &OrderResponse,
    time_in_force: TimeInForce,
) -> SubmitResponseOutcome {
    if immediate_rejection_reason(response, time_in_force).is_some() {
        SubmitResponseOutcome::Rejected
    } else if response.success && submit_response_venue_order_id(response).is_some() {
        SubmitResponseOutcome::Accepted
    } else if response
        .error_msg
        .as_deref()
        .is_some_and(|reason| !reason.trim().is_empty())
    {
        SubmitResponseOutcome::Rejected
    } else {
        SubmitResponseOutcome::Unknown
    }
}

pub(super) fn submit_response_venue_order_id(response: &OrderResponse) -> Option<VenueOrderId> {
    response
        .order_id
        .as_deref()
        .and_then(|order_id| VenueOrderId::new_checked(order_id).ok())
}

fn submit_response_is_unknown(
    response: &OrderResponse,
    expected_venue_order_id: VenueOrderId,
    time_in_force: TimeInForce,
    earlier_attempt_unknown: bool,
) -> bool {
    if earlier_attempt_unknown {
        !submit_response_confirms_expected(response, expected_venue_order_id, time_in_force)
    } else {
        submit_response_outcome(response, time_in_force) == SubmitResponseOutcome::Unknown
    }
}

fn submit_response_confirms_expected(
    response: &OrderResponse,
    expected_venue_order_id: VenueOrderId,
    time_in_force: TimeInForce,
) -> bool {
    submit_response_outcome(response, time_in_force) == SubmitResponseOutcome::Accepted
        && submit_response_venue_order_id(response) == Some(expected_venue_order_id)
}

pub(super) fn submit_response_unknown_reason(
    response: &OrderResponse,
    earlier_attempt_unknown: bool,
    expected_venue_order_id: VenueOrderId,
) -> String {
    if earlier_attempt_unknown {
        if submit_response_venue_order_id(response)
            .is_some_and(|venue_order_id| venue_order_id != expected_venue_order_id)
        {
            return "earlier attempt was ambiguous; final response returned an unexpected order ID"
                .to_string();
        }

        let final_response = response.error_msg.as_deref().map_or_else(
            || "no venue rejection reason".to_string(),
            sanitize_error_text,
        );

        format!("earlier attempt was ambiguous; final response: {final_response}")
    } else {
        "response contained neither a non-empty order ID nor a venue rejection reason".to_string()
    }
}

fn submit_retry_error(
    error: RetryError,
    saw_unknown_outcome: &AtomicBool,
    dispatched: bool,
) -> Error {
    match error {
        RetryError::OperationTimeout { .. } if dispatched => {
            saw_unknown_outcome.store(true, Ordering::Release);
            Error::Timeout
        }
        error @ RetryError::ElapsedBudgetExceeded { .. } if dispatched => {
            saw_unknown_outcome.store(true, Ordering::Release);
            Error::transport(error.to_string())
        }
        error @ RetryError::InvalidConfiguration { .. } => Error::bad_request(error.to_string()),
        error => retry_error(&error, dispatched),
    }
}

fn retry_error(error: &RetryError, dispatched: bool) -> Error {
    if dispatched {
        Error::transport(error.to_string())
    } else {
        Error::not_sent(error.to_string())
    }
}

// An earlier attempt may have canceled the order, so a later definitive failure stays ambiguous
fn cancel_failure(error: Error, saw_unknown_outcome: bool) -> Error {
    if saw_unknown_outcome && !error.is_submit_outcome_unknown() {
        Error::transport(format!(
            "cancel outcome unknown after an earlier attempt: {error}"
        ))
    } else {
        error
    }
}

pub(super) fn immediate_rejection_reason(
    response: &OrderResponse,
    time_in_force: TimeInForce,
) -> Option<&str> {
    if !response.success || response.status.is_some() {
        return None;
    }

    let reason = response.error_msg.as_deref()?;
    match time_in_force {
        TimeInForce::Fok if is_fok_unfilled(reason) => Some(reason),
        TimeInForce::Ioc if is_fak_unfilled(reason) => Some(reason),
        _ => None,
    }
}

fn is_fok_unfilled(reason: &str) -> bool {
    reason.contains("couldn't be fully filled")
        && reason.contains("FOK orders are fully filled or killed")
}

const FAK_UNFILLED_REASON: &str = concat!(
    "no orders found to match with FAK order. ",
    "FAK orders are partially filled or killed if no match is found.",
);

fn is_fak_unfilled(reason: &str) -> bool {
    reason == FAK_UNFILLED_REASON
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque, future::Future, sync::atomic::AtomicUsize, task::Poll,
        time::Duration,
    };

    use ahash::AHashSet;
    use axum::{
        Router,
        http::{HeaderValue, StatusCode, header::RETRY_AFTER},
        response::IntoResponse,
        routing::{delete, post},
    };
    use nautilus_core::string::secret::SecretString;
    use nautilus_model::{
        enums::OrderSide,
        identifiers::{AccountId, ClientOrderId},
        types::Money,
    };
    use nautilus_testkit::clock::with_clock_hold;
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        common::{
            credential::{Credential, EvmPrivateKey},
            enums::PolymarketSignatureType,
        },
        execution::settlement::registry::tests::force_trade_fault,
        http::{
            models::ClobBookLevel,
            rate_limits::{
                HEADER_RETRY_AFTER, PolymarketRateLimiter, RateLimitHeaders, TradingBucket,
            },
        },
        signing::eip712::OrderSigner,
    };

    const MATCHING_ENGINE_RESTART_BODY: &str = r#"{"error":"matching engine restarting"}"#;

    #[rstest]
    fn test_plan_market_buy_uses_book_tick_and_fee_bound() {
        let book = ClobMarketOrderBook {
            bids: vec![level("0.505", "100")],
            asks: vec![level("0.20", "25"), level("0.80", "100")],
            tick_size: Some(dec!(0.001)),
        };

        let buy = plan_market_order(
            &book,
            OrderSide::Buy,
            dec!(10),
            Some(dec!(10)),
            dec!(0.07),
            dec!(1),
        )
        .unwrap();
        let sell =
            plan_market_order(&book, OrderSide::Sell, dec!(10), None, dec!(0), dec!(1)).unwrap();

        let mut locks = super::super::collateral::CollateralLocks::default();
        locks
            .reservations
            .insert(ClientOrderId::from("O-LIMIT"), Money::from("2 pUSD"));
        let available = locks
            .available_for_market_buy(Money::from("10 pUSD"), &AHashSet::new())
            .unwrap();
        let reserved_by_ledger = plan_market_order(
            &book,
            OrderSide::Buy,
            dec!(10),
            Some(available),
            dec!(0.07),
            dec!(1),
        )
        .unwrap();

        assert_eq!(buy.price, dec!(0.80));
        assert_eq!(buy.signed_amount, dec!(9.34));
        assert_eq!(buy.tick_decimals, 3);
        assert_eq!(reserved_by_ledger.signed_amount, dec!(7.47));
        assert_eq!(sell.price, dec!(0.505));
        assert_eq!(sell.signed_amount, dec!(10));
        assert_eq!(sell.tick_decimals, 3);
    }

    fn level(price: &str, size: &str) -> ClobBookLevel {
        ClobBookLevel {
            price: price.to_string(),
            size: size.to_string(),
        }
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_trade_fault_blocks_http_submissions_after_rate_limit_wait(
        #[values("limit", "market", "batch")] kind: &str,
        #[values(false, true)] waiting: bool,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let count = posts.clone();

        let server = tokio::spawn(async move {
            let handler = post(move || {
                count.fetch_add(1, Ordering::Relaxed);
                async { (StatusCode::BAD_REQUEST, "unexpected POST") }
            });

            axum::serve(
                listener,
                Router::new()
                    .route("/order", handler.clone())
                    .route("/orders", handler),
            )
            .await
            .unwrap();
        });

        let signer = format!("fault-gate-{kind}-{waiting}");
        let settlement = Arc::new(SettlementRegistry::new(AccountId::from("POLYMARKET-001")));
        let submitter = submission_test_client(
            format!("http://{address}"),
            signer.clone(),
            settlement.clone(),
        );
        let limiter = PolymarketRateLimiter::for_signer(&signer);

        let headers = RateLimitHeaders::parse(
            &[("Poly-RateLimit-Remaining".to_string(), "0".to_string())].into(),
        );
        limiter
            .observe_response("/order", TradingBucket::Order, 0, 0, &headers, false)
            .await;

        if !waiting {
            force_trade_fault(&settlement, "fault-trade", "correction declined");
        }

        let started = tokio::time::Instant::now();
        let mut submission = Box::pin(post_submission(&submitter, kind));

        if waiting {
            std::future::poll_fn(|cx| {
                assert!(submission.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            force_trade_fault(&settlement, "fault-trade", "correction declined");
            tokio::time::advance(std::time::Duration::from_secs(1)).await;
        }

        let error = submission.await.unwrap_err().to_string();
        server.abort();

        assert_eq!(
            error,
            "bad request: Polymarket submissions for account POLYMARKET-001 are blocked until restart: settlement trade fault-trade is hard-faulted: correction declined"
        );
        assert_eq!(posts.load(Ordering::Relaxed), 0);

        if !waiting {
            assert_eq!(started.elapsed(), std::time::Duration::ZERO);
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_fault_during_submit_retry_preserves_unknown_outcome(
        #[values("limit", "market")] kind: &str,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let settlement = Arc::new(SettlementRegistry::new(AccountId::from("POLYMARKET-001")));
        let faulted = settlement.clone();
        let posts = Arc::new(AtomicUsize::new(0));
        let count = posts.clone();

        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/order",
                    post(move || {
                        count.fetch_add(1, Ordering::Relaxed);
                        force_trade_fault(&faulted, "retry-trade", "terminal conflict");
                        async { (StatusCode::SERVICE_UNAVAILABLE, "service unavailable") }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let submitter = submission_test_client(
            format!("http://{address}"),
            format!("retry-fault-{kind}"),
            settlement,
        );
        let error = post_submission(&submitter, kind).await.unwrap_err();
        server.abort();

        assert!(error.to_string().contains("retry-trade"), "{error}");

        if kind == "market" {
            let unknown = error.downcast_ref::<UnknownSubmitError>().unwrap();
            assert_eq!(
                unknown.expected_venue_order_id,
                VenueOrderId::from(
                    "0x1111111111111111111111111111111111111111111111111111111111111111"
                )
            );
            assert_eq!(unknown.expected_base_qty, dec!(50));
        } else {
            assert!(
                error
                    .downcast_ref::<Error>()
                    .unwrap()
                    .is_submit_outcome_unknown()
            );
        }

        assert_eq!(posts.load(Ordering::Relaxed), 1);
    }

    #[rstest]
    #[tokio::test]
    async fn test_healthy_submission_and_faulted_cancellation_reach_http(
        #[values("limit", "market", "batch")] kind: &str,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let cancels = Arc::new(AtomicUsize::new(0));
        let single_count = posts.clone();
        let batch_count = posts.clone();
        let cancel_count = cancels.clone();
        let response: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/http_order_response_ok.json"))
                .unwrap();
        let batch_response = vec![response.clone(), response.clone()];
        let cancellation: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/http_cancel_response_ok.json"))
                .unwrap();

        let server = tokio::spawn(async move {
            let router = Router::new()
                .route(
                    "/order",
                    post(move || {
                        single_count.fetch_add(1, Ordering::Relaxed);
                        let response = response.clone();
                        async move { axum::Json(response) }
                    })
                    .delete(move || {
                        cancel_count.fetch_add(1, Ordering::Relaxed);
                        let cancellation = cancellation.clone();
                        async move { axum::Json(cancellation) }
                    }),
                )
                .route(
                    "/orders",
                    post(move || {
                        batch_count.fetch_add(1, Ordering::Relaxed);
                        let response = batch_response.clone();
                        async move { axum::Json(response) }
                    }),
                );

            axum::serve(listener, router).await.unwrap();
        });

        let settlement = Arc::new(SettlementRegistry::new(AccountId::from("POLYMARKET-001")));
        let submitter = submission_test_client(
            format!("http://{address}"),
            format!("healthy-control-{kind}"),
            settlement.clone(),
        );
        post_submission(&submitter, kind).await.unwrap();
        force_trade_fault(&settlement, "cancel-trade", "terminal conflict");
        let canceled_order_id = VenueOrderId::from(
            "0xb816482a1234567890abcdef1234567890abcdef1234567890abcdef12345678",
        );
        assert_eq!(
            settlement.terminal_confirmed_fill_quantity(&canceled_order_id),
            Some(Decimal::ZERO)
        );

        let response = submitter
            .cancel_order(canceled_order_id.as_str())
            .await
            .unwrap();
        server.abort();

        assert_eq!(response.canceled, vec![canceled_order_id.to_string()]);
        assert_eq!(response.not_canceled, ahash::AHashMap::new());
        assert_eq!(
            settlement.terminal_confirmed_fill_quantity(&canceled_order_id),
            None
        );
        assert_eq!(posts.load(Ordering::Relaxed), 1);
        assert_eq!(cancels.load(Ordering::Relaxed), 1);
    }

    #[rstest]
    #[case::delay(Some("1.5"), Some(Duration::from_millis(1_500)))]
    #[case::missing(None, None)]
    #[case::non_numeric(Some("soon"), None)]
    #[tokio::test]
    async fn test_too_early_batch_submit_carries_retry_after_without_retrying(
        #[case] retry_after: Option<&'static str>,
        #[case] expected: Option<Duration>,
    ) {
        let (url, bodies, server) = serve_order_replies(vec![(
            StatusCode::TOO_EARLY,
            retry_after,
            MATCHING_ENGINE_RESTART_BODY.to_string(),
        )])
        .await;
        let submitter = submission_test_client(
            url,
            format!("too-early-batch-{retry_after:?}"),
            Arc::new(SettlementRegistry::new(AccountId::from("POLYMARKET-001"))),
        );

        let error = post_submission(&submitter, "batch").await.unwrap_err();
        server.abort();
        let error = error.downcast_ref::<Error>().unwrap();

        assert_eq!(
            error.to_string(),
            "HTTP error 425: matching engine restarting"
        );
        assert_eq!(error.retry_after(), expected);
        assert_eq!(bodies.lock().len(), 1);
    }

    #[rstest]
    #[tokio::test]
    async fn test_too_early_retry_resends_request_after_delay(
        #[values("limit", "market", "cancel", "cancel_market", "cancel_batch")] kind: &str,
    ) {
        let accepted = if kind.starts_with("cancel") {
            include_str!("../../test_data/http_cancel_response_ok.json")
        } else {
            include_str!("../../test_data/http_order_response_ok.json")
        };

        let (url, bodies, server) = serve_order_replies(vec![
            (
                StatusCode::TOO_EARLY,
                Some("1.5"),
                MATCHING_ENGINE_RESTART_BODY.to_string(),
            ),
            (StatusCode::OK, None, accepted.to_string()),
        ])
        .await;

        let submitter = submission_test_client_with_retry(
            url,
            format!("too-early-retry-{kind}"),
            Arc::new(SettlementRegistry::new(AccountId::from("POLYMARKET-001"))),
            RetryConfig {
                max_retries: 1,
                initial_delay_ms: 1,
                max_delay_ms: 1,
                jitter_ms: 0,
                max_elapsed_ms: Some(10_000),
                ..RetryConfig::default()
            },
        );

        let result = send_command(&submitter, kind).await;
        server.abort();
        let bodies = bodies.lock();

        result.unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0], bodies[1]);
    }

    #[rstest]
    #[tokio::test]
    async fn test_too_early_after_ambiguous_submit_stays_unknown_beyond_retry_budget(
        #[values("limit", "market")] kind: &str,
    ) {
        let (url, bodies, server) = serve_order_replies(vec![
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                r#"{"error":"internal error"}"#.to_string(),
            ),
            (
                StatusCode::TOO_EARLY,
                Some("60"),
                MATCHING_ENGINE_RESTART_BODY.to_string(),
            ),
        ])
        .await;

        let submitter = submission_test_client_with_retry(
            url,
            format!("too-early-ambiguous-{kind}"),
            Arc::new(SettlementRegistry::new(AccountId::from("POLYMARKET-001"))),
            RetryConfig {
                max_retries: 2,
                initial_delay_ms: 1,
                max_delay_ms: 1,
                jitter_ms: 0,
                max_elapsed_ms: Some(10_000),
                ..RetryConfig::default()
            },
        );

        let error = post_submission(&submitter, kind).await.unwrap_err();
        server.abort();
        let bodies = bodies.lock();

        if kind == "market" {
            let unknown = error.downcast_ref::<UnknownSubmitError>().unwrap();
            assert_eq!(unknown.reason, "HTTP error 425: matching engine restarting");
            assert_eq!(
                unknown.expected_venue_order_id,
                VenueOrderId::from(
                    "0x1111111111111111111111111111111111111111111111111111111111111111"
                )
            );
            assert_eq!(unknown.expected_base_qty, dec!(50));
        } else {
            assert_eq!(
                error.to_string(),
                "transport error: submit outcome unknown after an earlier attempt: HTTP error 425: matching engine restarting"
            );
        }

        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0], bodies[1]);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_rate_limit_block_delays_command_dispatch(
        #[values("limit", "market", "batch", "cancel", "cancel_market", "cancel_batch")] kind: &str,
    ) {
        let signer = format!("dispatch-block-{kind}");

        let submitter = submission_test_client_with_retry(
            "invalid-url".to_string(),
            signer.clone(),
            Arc::new(SettlementRegistry::new(AccountId::from("POLYMARKET-001"))),
            RetryConfig {
                max_retries: 0,
                max_elapsed_ms: Some(180_000),
                ..RetryConfig::default()
            },
        );

        block_trading_bucket(&signer, kind, "120").await;
        with_clock_hold("command rate-limit boundary", async {
            let mut submission = Box::pin(send_command(&submitter, kind));
            assert!(futures_util::poll!(&mut submission).is_pending());

            tokio::time::advance(Duration::from_millis(119_999)).await;
            assert!(futures_util::poll!(&mut submission).is_pending());

            tokio::time::advance(Duration::from_millis(1)).await;
            let error = submission.await.unwrap_err();
            assert!(format!("{error:#}").contains("URL parse error: relative URL without a base"));
        })
        .await;
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_rate_limit_block_longer_than_request_timeouts_still_sends(
        #[values("limit", "market", "batch", "cancel", "cancel_market", "cancel_batch")] kind: &str,
    ) {
        let accepted = if kind.starts_with("cancel") {
            include_str!("../../test_data/http_cancel_response_ok.json").to_string()
        } else if kind == "batch" {
            let accepted = include_str!("../../test_data/http_order_response_ok.json");
            format!("[{accepted},{accepted}]")
        } else {
            include_str!("../../test_data/http_order_response_ok.json").to_string()
        };

        let (url, bodies, server) =
            serve_order_replies(vec![(StatusCode::OK, None, accepted)]).await;
        let signer = format!("long-block-{kind}");
        let submitter = budget_test_client(url, &signer, Some(1_000));
        block_trading_bucket(&signer, kind, "120").await;

        // Keep virtual time fixed during loopback I/O and advance only the rate-limit wait.
        let result = with_clock_hold("rate-limited submission", async {
            let started = tokio::time::Instant::now();
            let mut submission = Box::pin(send_command(&submitter, kind));
            assert!(futures_util::poll!(&mut submission).is_pending());
            tokio::time::advance(Duration::from_secs(120)).await;
            let result = submission.await;
            assert_eq!(started.elapsed(), Duration::from_secs(120));
            result
        })
        .await;
        server.abort();
        result.unwrap();
        assert_eq!(bodies.lock().len(), 1);
    }

    #[rstest]
    #[case::limit("limit", "/order order")]
    #[case::market("market", "/order order")]
    #[case::batch("batch", "/orders order")]
    #[case::cancel("cancel", "/order cancel")]
    #[case::cancel_market("cancel_market", "/cancel-market-orders cancel")]
    #[case::cancel_batch("cancel_batch", "/orders cancel")]
    #[tokio::test(start_paused = true)]
    async fn test_rate_limit_block_past_retry_budget_is_not_sent(
        #[case] kind: &str,
        #[case] endpoint_bucket: &str,
    ) {
        let (url, bodies, server) = serve_order_replies(Vec::new()).await;
        let signer = format!("budget-block-{kind}");
        let submitter = budget_test_client(url, &signer, None);
        block_trading_bucket(&signer, kind, "300").await;

        let started = tokio::time::Instant::now();
        let error = send_command(&submitter, kind).await.unwrap_err();
        server.abort();

        let expected = format!(
            "not sent: {endpoint_bucket} rate-limit wait of 300000ms exceeds the remaining 180000ms budget"
        );

        if kind == "cancel_batch" {
            let failure = error.downcast_ref::<CancelOrdersError>().unwrap();
            assert_eq!(failure.error.to_string(), expected);
            assert_eq!(failure.failed_range, 0..1);
            assert_eq!(failure.attempted_end, 0);
        } else {
            let error = error.downcast_ref::<Error>().unwrap();
            assert_eq!(error.to_string(), expected);
            assert!(matches!(error, Error::NotSent(_)));
        }

        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(bodies.lock().is_empty());
    }

    #[rstest]
    #[case::limit("limit", "/order order")]
    #[case::market("market", "/order order")]
    #[case::cancel("cancel", "/order cancel")]
    #[case::cancel_market("cancel_market", "/cancel-market-orders cancel")]
    #[case::cancel_batch("cancel_batch", "/orders cancel")]
    #[tokio::test(start_paused = true)]
    async fn test_not_sent_retry_after_ambiguous_attempt_stays_unknown(
        #[case] kind: &str,
        #[case] endpoint_bucket: &str,
    ) {
        let (url, bodies, server) = serve_order_replies(vec![(
            StatusCode::INTERNAL_SERVER_ERROR,
            Some("300"),
            r#"{"error":"internal error"}"#.to_string(),
        )])
        .await;
        let signer = format!("ambiguous-block-{kind}");
        let submitter = budget_test_client(url, &signer, None);
        let limiter = PolymarketRateLimiter::for_signer(&signer);
        let bucket = trading_bucket(kind);
        let error = with_clock_hold("ambiguous submission retry", async {
            let started = tokio::time::Instant::now();
            let mut submission = Box::pin(send_command(&submitter, kind));
            tokio::select! {
                biased;
                result = &mut submission => panic!("submission returned before retry backoff: {result:?}"),
                () = async {
                    loop {
                        // The expired deadline prevents token debits, and the held clock
                        // prevents refill or block expiry for this test's signer.
                        let error = limiter.acquire("/order", bucket, 1, Some(started)).await.unwrap_err();
                        if error.to_string().contains("rate-limit wait of 300000ms") {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                } => {}
            }
            assert!(futures_util::poll!(&mut submission).is_pending());
            assert_eq!(bodies.lock().len(), 1);
            assert_eq!(started.elapsed(), Duration::ZERO);
            tokio::time::advance(Duration::from_millis(1)).await;
            let error = submission.await.unwrap_err();
            assert_eq!(started.elapsed(), Duration::from_millis(1));
            error
        }).await;
        server.abort();

        let not_sent = format!(
            "not sent: {endpoint_bucket} rate-limit wait of 299999ms exceeds the remaining 179999ms budget"
        );

        match kind {
            "market" => {
                let unknown = error.downcast_ref::<UnknownSubmitError>().unwrap();
                assert_eq!(unknown.reason, not_sent);
            }
            "limit" => assert_eq!(
                error.to_string(),
                format!(
                    "transport error: submit outcome unknown after an earlier attempt: {not_sent}"
                )
            ),
            "cancel_batch" => {
                let failure = error.downcast_ref::<CancelOrdersError>().unwrap();
                assert_eq!(
                    failure.error.to_string(),
                    format!(
                        "transport error: cancel outcome unknown after an earlier attempt: {not_sent}"
                    )
                );
                assert_eq!(failure.failed_range, 0..1);
                assert_eq!(failure.attempted_end, 1);
            }
            _ => assert_eq!(
                error.to_string(),
                format!(
                    "transport error: cancel outcome unknown after an earlier attempt: {not_sent}"
                )
            ),
        }

        assert_eq!(bodies.lock().len(), 1);
    }

    #[rstest]
    #[tokio::test]
    async fn test_definitive_cancel_retry_after_ambiguous_attempt_stays_unknown(
        #[values("cancel", "cancel_market", "cancel_batch")] kind: &str,
    ) {
        let (url, bodies, server) = serve_order_replies(vec![
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                r#"{"error":"internal error"}"#.to_string(),
            ),
            (
                StatusCode::BAD_REQUEST,
                None,
                r#"{"error":"invalid order id"}"#.to_string(),
            ),
        ])
        .await;
        let submitter = budget_test_client(url, &format!("ambiguous-then-rejected-{kind}"), None);

        let error = tokio::time::timeout(Duration::from_secs(60), send_command(&submitter, kind))
            .await
            .expect("cancel did not complete after ambiguous attempt")
            .unwrap_err();
        server.abort();

        let expected = "transport error: cancel outcome unknown after an earlier attempt: HTTP error 400: invalid order id";

        if kind == "cancel_batch" {
            let failure = error.downcast_ref::<CancelOrdersError>().unwrap();
            assert_eq!(failure.error.to_string(), expected);
            assert_eq!(failure.failed_range, 0..1);
            assert_eq!(failure.attempted_end, 1);
        } else {
            assert_eq!(error.to_string(), expected);
        }

        assert_eq!(bodies.lock().len(), 2);
    }

    #[rstest]
    #[case::limit(
        "limit",
        "transport error: submit outcome unknown after an earlier attempt: transport error: Retry budget exceeded (1/2)"
    )]
    #[case::market("market", "transport error: Retry budget exceeded (1/2)")]
    #[case::cancel("cancel", "transport error: Retry budget exceeded (1/2)")]
    #[case::cancel_market("cancel_market", "transport error: Retry budget exceeded (1/2)")]
    #[case::cancel_batch("cancel_batch", "transport error: Retry budget exceeded (1/2)")]
    #[tokio::test(start_paused = true)]
    async fn test_budget_expiry_during_sent_request_stays_unknown(
        #[case] kind: &str,
        #[case] expected: &str,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let request_received = Arc::new(tokio::sync::Notify::new());
        let arrived = request_received.clone();

        let server = tokio::spawn(async move {
            let handler = move || {
                count.fetch_add(1, Ordering::Relaxed);
                arrived.notify_one();
                std::future::pending::<StatusCode>()
            };

            let router = Router::new()
                .route("/order", post(handler.clone()).delete(handler.clone()))
                .route("/orders", delete(handler.clone()))
                .route("/cancel-market-orders", delete(handler));
            axum::serve(listener, router).await.unwrap();
        });

        // The 1 s budget expires before the 5 s HTTP timeout while the venue holds the request
        let submitter = submission_test_client_with_retry(
            format!("http://{address}"),
            format!("in-flight-budget-{kind}"),
            Arc::new(SettlementRegistry::new(AccountId::from("POLYMARKET-001"))),
            RetryConfig {
                max_retries: 1,
                initial_delay_ms: 1,
                max_delay_ms: 1,
                jitter_ms: 0,
                max_elapsed_ms: Some(1_000),
                ..RetryConfig::default()
            },
        );

        let error = with_clock_hold("in-flight submission budget expiry", async {
            let mut submission = Box::pin(send_command(&submitter, kind));
            tokio::select! {
                result = &mut submission => panic!("submission returned before reaching the venue: {result:?}"),
                () = request_received.notified() => {}
            }
            tokio::time::advance(Duration::from_millis(999)).await;
            assert!(futures_util::poll!(&mut submission).is_pending());
            tokio::time::advance(Duration::from_millis(1)).await;
            submission.await.unwrap_err()
        }).await;
        server.abort();

        match kind {
            "market" => {
                let unknown = error.downcast_ref::<UnknownSubmitError>().unwrap();
                assert_eq!(unknown.reason, expected);
            }
            "cancel_batch" => {
                let failure = error.downcast_ref::<CancelOrdersError>().unwrap();
                assert_eq!(failure.error.to_string(), expected);
                assert_eq!(failure.failed_range, 0..1);
                assert_eq!(failure.attempted_end, 1);
            }
            _ => assert_eq!(error.to_string(), expected),
        }

        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    fn budget_test_client(
        url: String,
        signer: &str,
        operation_timeout_ms: Option<u64>,
    ) -> OrderSubmitter {
        submission_test_client_with_retry(
            url,
            signer.to_string(),
            Arc::new(SettlementRegistry::new(AccountId::from("POLYMARKET-001"))),
            RetryConfig {
                max_retries: 1,
                initial_delay_ms: 1,
                max_delay_ms: 1,
                jitter_ms: 0,
                operation_timeout_ms,
                max_elapsed_ms: Some(180_000),
                ..RetryConfig::default()
            },
        )
    }

    async fn block_trading_bucket(signer: &str, kind: &str, retry_after: &str) {
        let bucket = trading_bucket(kind);
        let headers = RateLimitHeaders::parse(
            &[(HEADER_RETRY_AFTER.to_string(), retry_after.to_string())].into(),
        );
        PolymarketRateLimiter::for_signer(signer)
            .observe_response("/order", bucket, 0, 0, &headers, false)
            .await;
    }

    fn trading_bucket(kind: &str) -> TradingBucket {
        if kind.starts_with("cancel") {
            TradingBucket::Cancel
        } else {
            TradingBucket::Order
        }
    }

    fn submission_test_client(
        url: String,
        address: String,
        settlement: Arc<SettlementRegistry>,
    ) -> OrderSubmitter {
        submission_test_client_with_retry(
            url,
            address,
            settlement,
            RetryConfig {
                max_retries: 1,
                initial_delay_ms: 1,
                max_delay_ms: 1,
                jitter_ms: 0,
                ..RetryConfig::default()
            },
        )
    }

    fn submission_test_client_with_retry(
        url: String,
        address: String,
        settlement: Arc<SettlementRegistry>,
        retry_config: RetryConfig,
    ) -> OrderSubmitter {
        let credential = Credential::new(
            SecretString::from("test-key"),
            SecretString::from("dGVzdA=="),
            SecretString::from("test-passphrase"),
        )
        .unwrap();
        let http_client =
            PolymarketClobHttpClient::new(credential, address.clone(), Some(url), 5).unwrap();
        let private_key = EvmPrivateKey::new(
            "0x7234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
        )
        .unwrap();

        let builder = Arc::new(PolymarketOrderBuilder::new(
            OrderSigner::new(&private_key).unwrap(),
            address.clone(),
            address,
            PolymarketSignatureType::Eoa,
        ));

        OrderSubmitter::new(http_client, builder, retry_config, settlement)
    }

    async fn post_submission(submitter: &OrderSubmitter, kind: &str) -> anyhow::Result<()> {
        let order =
            serde_json::from_str(include_str!("../../test_data/http_signed_order.json")).unwrap();
        let venue_order_id = VenueOrderId::from(
            "0x1111111111111111111111111111111111111111111111111111111111111111",
        );

        if kind == "market" {
            submitter
                .post_market_order_submission(SignedMarketOrderSubmission {
                    order,
                    order_type: PolymarketOrderType::FAK,
                    expected_base_qty: dec!(50),
                    expected_venue_order_id: venue_order_id,
                })
                .await?;
        } else {
            let submission = SignedLimitOrderSubmission {
                order,
                order_type: PolymarketOrderType::GTC,
                post_only: true,
                expected_venue_order_id: venue_order_id,
                expected_base_qty: Quantity::from("50"),
            };

            if kind == "batch" {
                submitter
                    .post_limit_order_submissions(vec![submission.clone(), submission])
                    .await?;
            } else {
                submitter
                    .post_limit_order_submission(submission, true)
                    .await?;
            }
        }

        Ok(())
    }

    async fn send_command(submitter: &OrderSubmitter, kind: &str) -> anyhow::Result<()> {
        let venue_order_id = "0xb816482a1234567890abcdef1234567890abcdef1234567890abcdef12345678";

        match kind {
            "cancel" => submitter
                .cancel_order(venue_order_id)
                .await
                .map(drop)
                .map_err(anyhow::Error::from),
            "cancel_market" => submitter
                .cancel_market_orders("12345")
                .await
                .map(drop)
                .map_err(anyhow::Error::from),
            "cancel_batch" => submitter
                .cancel_orders(&[venue_order_id])
                .await
                .map(drop)
                .map_err(anyhow::Error::from),
            _ => post_submission(submitter, kind).await,
        }
    }

    async fn serve_order_replies(
        replies: Vec<(StatusCode, Option<&'static str>, String)>,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let received = bodies.clone();
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));

        let handler = move |body: String| {
            received.lock().push(body);
            let reply = replies.lock().pop_front();
            async move {
                let Some((status, retry_after, body)) = reply else {
                    return (StatusCode::NOT_IMPLEMENTED, "no reply scripted").into_response();
                };

                let mut response = (status, body).into_response();
                if let Some(retry_after) = retry_after {
                    response
                        .headers_mut()
                        .insert(RETRY_AFTER, HeaderValue::from_static(retry_after));
                }

                response
            }
        };

        let server = tokio::spawn(async move {
            let router = Router::new()
                .route("/order", post(handler.clone()).delete(handler.clone()))
                .route("/orders", post(handler.clone()).delete(handler.clone()))
                .route("/cancel-market-orders", delete(handler));
            axum::serve(listener, router).await.unwrap();
        });

        (format!("http://{address}"), bodies, server)
    }

    #[rstest]
    #[case::local_burst(false, 120)]
    #[case::operation_timeout(true, 121)]
    #[tokio::test]
    async fn test_cancel_orders_attempted_range_after_local_wait(
        #[case] operation_timeout: bool,
        #[case] expected_end: usize,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/orders",
                    delete(|| async { (StatusCode::BAD_REQUEST, "{}") }),
                ),
            )
            .await
            .unwrap();
        });

        let signer_address = format!("0xlocal-burst-cancel-{operation_timeout}");
        let limiter = PolymarketRateLimiter::for_signer(&signer_address);
        let headers = RateLimitHeaders::parse(
            &[
                ("Poly-RateLimit-Tier".to_string(), "Gold".to_string()),
                ("Poly-RateLimit-Remaining".to_string(), "0".to_string()),
            ]
            .into(),
        );
        limiter
            .observe_response("/orders", TradingBucket::Cancel, 0, 0, &headers, false)
            .await;
        let credential = Credential::new(
            SecretString::from("test-key"),
            SecretString::from("dGVzdA=="),
            SecretString::from("test-passphrase"),
        )
        .unwrap();
        let http_client = PolymarketClobHttpClient::new(
            credential,
            signer_address.clone(),
            Some(format!("http://{address}")),
            5,
        )
        .unwrap();
        let private_key = EvmPrivateKey::new(
            "0x7234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
        )
        .unwrap();

        let builder = Arc::new(PolymarketOrderBuilder::new(
            OrderSigner::new(&private_key).unwrap(),
            signer_address.clone(),
            signer_address,
            PolymarketSignatureType::Eoa,
        ));

        let submitter = OrderSubmitter::new(
            http_client,
            builder,
            RetryConfig {
                max_retries: 0,
                operation_timeout_ms: Some(if operation_timeout { 10 } else { 30_000 }),
                ..RetryConfig::default()
            },
            Arc::new(SettlementRegistry::new(AccountId::from("POLYMARKET-001"))),
        );

        let ids = (0..121).map(|index| index.to_string()).collect::<Vec<_>>();
        let refs = ids.iter().map(String::as_str).collect::<Vec<_>>();
        let mut cancellation = Box::pin(submitter.cancel_orders(&refs));
        std::future::poll_fn(|cx| {
            assert!(cancellation.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        if !operation_timeout {
            let headers = RateLimitHeaders::parse(
                &[("Poly-RateLimit-Tier".to_string(), "Standard".to_string())].into(),
            );
            limiter
                .observe_response("/orders", TradingBucket::Cancel, 0, 0, &headers, false)
                .await;
        }

        let error = tokio::time::timeout(std::time::Duration::from_secs(5), cancellation)
            .await
            .unwrap()
            .unwrap_err();
        server.abort();

        assert_eq!(error.failed_range, 0..expected_end);
        assert_eq!(error.attempted_end, expected_end);
        assert!(matches!(error.error, Error::Http { status: 400, .. }));

        assert!(error.response.canceled.is_empty());
        assert!(error.response.not_canceled.is_empty());
    }

    #[rstest]
    #[case::buy(dec!(4_800_000), dec!(5_202_897), PolymarketOrderSide::Buy, dec!(5.202897))]
    #[case::sell(dec!(5_200_000), dec!(4_992_000), PolymarketOrderSide::Sell, dec!(5.2))]
    fn test_signed_base_quantity_uses_share_denominated_wire_leg(
        #[case] maker_amount: Decimal,
        #[case] taker_amount: Decimal,
        #[case] side: PolymarketOrderSide,
        #[case] expected: Decimal,
    ) {
        assert_eq!(
            signed_base_quantity(maker_amount, taker_amount, side),
            expected
        );
    }

    #[rstest]
    fn test_rate_limit_is_definitive_unless_an_earlier_attempt_was_unknown() {
        let signer_limited = Error::RateLimit {
            endpoint: "/order",
            token_cost: 1,
            retry_after_ms: Some(2_000),
            message: "rate limit exceeded".to_string(),
            signer_limited: true,
        };

        let bare_rate_limit = Error::rate_limit("/order", 1, Some(2_000));

        assert!(!submit_outcome_is_unknown(&signer_limited, false));
        assert!(submit_outcome_is_unknown(&signer_limited, true));
        assert!(submit_outcome_is_unknown(&bare_rate_limit, false));
        assert!(submit_outcome_is_unknown(
            &Error::transport("connection reset"),
            false
        ));
        assert!(submit_outcome_is_unknown(&Error::Timeout, false));
    }

    #[rstest]
    #[case::accepted(
        TimeInForce::Gtc,
        true,
        Some("0xorder"),
        None,
        SubmitResponseOutcome::Accepted
    )]
    #[case::rejected(
        TimeInForce::Gtc,
        false,
        None,
        Some("rejected"),
        SubmitResponseOutcome::Rejected
    )]
    #[case::successful_rejection(
        TimeInForce::Gtc,
        true,
        Some(""),
        Some("rejected"),
        SubmitResponseOutcome::Rejected
    )]
    #[case::missing_id(TimeInForce::Gtc, true, None, None, SubmitResponseOutcome::Unknown)]
    #[case::empty_id(TimeInForce::Gtc, true, Some(""), None, SubmitResponseOutcome::Unknown)]
    #[case::whitespace_id_rejection(
        TimeInForce::Gtc,
        true,
        Some(" \t"),
        Some("rejected"),
        SubmitResponseOutcome::Rejected
    )]
    #[case::non_ascii_id(
        TimeInForce::Gtc,
        true,
        Some("é"),
        None,
        SubmitResponseOutcome::Unknown
    )]
    #[case::whitespace_reason(
        TimeInForce::Gtc,
        false,
        None,
        Some(" \n\t"),
        SubmitResponseOutcome::Unknown
    )]
    #[case::fok_unfilled(
        TimeInForce::Fok,
        true,
        Some("0xfok"),
        Some("order couldn't be fully filled. FOK orders are fully filled or killed."),
        SubmitResponseOutcome::Rejected
    )]
    #[case::fak_unfilled(
        TimeInForce::Ioc,
        true,
        Some("0xfak"),
        Some(FAK_UNFILLED_REASON),
        SubmitResponseOutcome::Rejected
    )]
    #[case::fak_unfilled_for_resting_order(
        TimeInForce::Gtc,
        true,
        Some("0xgtc"),
        Some(FAK_UNFILLED_REASON),
        SubmitResponseOutcome::Accepted
    )]
    #[case::fak_near_match(
        TimeInForce::Ioc,
        true,
        Some("0xfak"),
        Some("no orders found to match with FAK order"),
        SubmitResponseOutcome::Accepted
    )]
    fn test_submit_response_outcome(
        #[case] time_in_force: TimeInForce,
        #[case] success: bool,
        #[case] order_id: Option<&str>,
        #[case] error_msg: Option<&str>,
        #[case] expected: SubmitResponseOutcome,
    ) {
        let response = OrderResponse {
            success,
            order_id: order_id.map(str::to_string),
            status: None,
            making_amount: None,
            taking_amount: None,
            transaction_hashes: None,
            trade_ids: None,
            error_msg: error_msg.map(str::to_string),
        };

        assert_eq!(submit_response_outcome(&response, time_in_force), expected);
    }

    #[rstest]
    #[case::mismatched(
        true,
        Some("0xother"),
        Some("rejected"),
        "earlier attempt was ambiguous; final response returned an unexpected order ID"
    )]
    #[case::matching(
        true,
        Some("0xexpected"),
        Some("rejected"),
        "earlier attempt was ambiguous; final response: rejected"
    )]
    #[case::missing(
        true,
        None,
        Some("rejected"),
        "earlier attempt was ambiguous; final response: rejected"
    )]
    #[case::no_reason(
        true,
        Some("0xexpected"),
        None,
        "earlier attempt was ambiguous; final response: no venue rejection reason"
    )]
    #[case::invalid_id(
        true,
        Some("not ASCII \u{00e9}"),
        Some("rejected"),
        "earlier attempt was ambiguous; final response: rejected"
    )]
    #[case::first_attempt(
        false,
        None,
        None,
        "response contained neither a non-empty order ID nor a venue rejection reason"
    )]
    fn test_submit_response_unknown_reason(
        #[case] earlier_attempt_unknown: bool,
        #[case] order_id: Option<&str>,
        #[case] error_msg: Option<&str>,
        #[case] expected: &str,
    ) {
        let response = OrderResponse {
            success: false,
            order_id: order_id.map(str::to_string),
            status: None,
            making_amount: None,
            taking_amount: None,
            transaction_hashes: None,
            trade_ids: None,
            error_msg: error_msg.map(str::to_string),
        };

        let reason = submit_response_unknown_reason(
            &response,
            earlier_attempt_unknown,
            VenueOrderId::from("0xexpected"),
        );

        assert_eq!(reason, expected);
    }

    #[rstest]
    fn test_submit_response_matched_fok_confirms_expected_order_id() {
        let expected_venue_order_id = VenueOrderId::from("0xmatched-fok");

        let response = OrderResponse {
            success: true,
            order_id: Some(expected_venue_order_id.to_string()),
            status: Some(crate::http::query::OrderResponseStatus::Matched),
            making_amount: None,
            taking_amount: None,
            transaction_hashes: None,
            trade_ids: None,
            error_msg: Some(
                "order couldn't be fully filled. FOK orders are fully filled or killed."
                    .to_string(),
            ),
        };

        assert_eq!(
            submit_response_outcome(&response, TimeInForce::Fok),
            SubmitResponseOutcome::Accepted
        );
        assert!(submit_response_confirms_expected(
            &response,
            expected_venue_order_id,
            TimeInForce::Fok
        ));
    }

    #[rstest]
    fn test_submit_response_confirms_only_expected_order_id() {
        let expected_venue_order_id = VenueOrderId::from("0xexpected");

        let mut response = OrderResponse {
            success: true,
            order_id: Some(expected_venue_order_id.to_string()),
            status: None,
            making_amount: None,
            taking_amount: None,
            transaction_hashes: None,
            trade_ids: None,
            error_msg: None,
        };

        assert!(submit_response_confirms_expected(
            &response,
            expected_venue_order_id,
            TimeInForce::Gtc
        ));

        response.order_id = Some("0xother".to_string());
        assert!(!submit_response_confirms_expected(
            &response,
            expected_venue_order_id,
            TimeInForce::Gtc
        ));
    }

    #[rstest]
    #[case::operation_timeout(
        RetryError::OperationTimeout { timeout_ms: 500 },
        true,
        true,
        "timeout"
    )]
    #[case::elapsed_budget(
        RetryError::ElapsedBudgetExceeded {
            attempt: 2,
            max_attempts: 3,
            last_error: None,
        },
        true,
        true,
        "transport error: Retry budget exceeded (2/3)"
    )]
    #[case::canceled(RetryError::Canceled, true, false, "transport error: canceled")]
    #[case::operation_timeout_not_dispatched(
        RetryError::OperationTimeout { timeout_ms: 500 },
        false,
        false,
        "not sent: Timed out after 500ms"
    )]
    #[case::elapsed_budget_not_dispatched(
        RetryError::ElapsedBudgetExceeded {
            attempt: 1,
            max_attempts: 3,
            last_error: None,
        },
        false,
        false,
        "not sent: Retry budget exceeded (1/3)"
    )]
    #[case::canceled_not_dispatched(RetryError::Canceled, false, false, "not sent: canceled")]
    #[case::invalid_configuration(
        RetryError::InvalidConfiguration {
            message: "invalid".to_string(),
        },
        false,
        false,
        "bad request: Invalid configuration: invalid"
    )]
    fn test_submit_retry_error_tracks_ambiguous_control_errors(
        #[case] retry_error: RetryError,
        #[case] dispatched: bool,
        #[case] expected_unknown: bool,
        #[case] expected_error: &str,
    ) {
        let saw_unknown_outcome = AtomicBool::new(false);

        let error = submit_retry_error(retry_error, &saw_unknown_outcome, dispatched);

        assert_eq!(
            saw_unknown_outcome.load(Ordering::Acquire),
            expected_unknown
        );
        assert_eq!(error.to_string(), expected_error);
    }
}
