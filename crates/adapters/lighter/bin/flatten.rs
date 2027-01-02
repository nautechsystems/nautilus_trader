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

//! Cancels every open order on the Lighter account and closes any remaining
//! position with an IOC market order on the opposite side.
//!
//! Usage:
//! ```bash
//! cargo run --bin lighter-flatten --features examples -p nautilus-lighter
//! ```
//!
//! Set `LIGHTER_DEPLOYMENT` to `lighter` or `robinhood` and `LIGHTER_ENVIRONMENT`
//! to `mainnet` or `testnet`. Omitted selectors default to Lighter Mainnet. The
//! matching deployment and environment credential namespace supplies the account
//! index, API key index, and API secret.
//!
//! The tool submits one account-wide cancellation, then closes positions from
//! one account snapshot. It does not confirm or retry the requests. Stop other
//! writers for the account before use.

use std::{collections::HashSet, fmt::Display, str::FromStr, sync::Arc, time::Duration};

use anyhow::Context;
use nautilus_common::logging::{init_logging, logger::LoggerConfig, writer::FileWriterConfig};
use nautilus_core::UUID4;
use nautilus_lighter::{
    common::{
        credential::Credential,
        enums::{
            LighterCancelAllTimeInForce, LighterDeployment, LighterEnvironment, LighterOrderType,
            LighterTimeInForce, LighterTxType,
        },
        symbol::MarketRegistry,
    },
    config::LighterExecutionClientConfig,
    http::{
        client::{LighterHttpClient, LighterRawHttpClient},
        query::LighterOrderBookDetailsQuery,
    },
    signing::{
        auth_token::build_auth_token_for,
        nonce::NonceManager,
        tx::{
            CancelAllOrdersTxInfo, CreateOrderTxInfo, L2TxAttributes, OrderInfo, TxContext,
            TxInfoJson,
        },
    },
    websocket::{LighterWebSocketClient, LighterWsChannel, NautilusWsMessage},
};
use nautilus_live::book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS;
use nautilus_model::{
    enums::PositionSide,
    identifiers::{AccountId, InstrumentId, TraderId},
    instruments::{Instrument, InstrumentAny},
    reports::PositionStatusReport,
};
use nautilus_network::websocket::TransportBackend;
use rust_decimal::Decimal;

const DEFAULT_TX_EXPIRY_MS: i64 = 5 * 60 * 1_000;
const POSITION_WAIT: Duration = Duration::from_secs(8);
const SETTLE_WAIT: Duration = Duration::from_secs(2);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _log_guard = init_logging(
        TraderId::from("FLATTEN-001"),
        UUID4::new(),
        LoggerConfig {
            stdout_level: log::LevelFilter::Info,
            ..Default::default()
        },
        FileWriterConfig::default(),
    )?;

    let deployment: LighterDeployment = read_selection("LIGHTER_DEPLOYMENT")?;
    let environment: LighterEnvironment = read_selection("LIGHTER_ENVIRONMENT")?;

    let target = LighterExecutionClientConfig {
        deployment,
        environment,
        ..Default::default()
    };

    let venue = target.resolved_venue();
    let chain_id = target.chain_id();

    log::info!("Deployment: {deployment:?}, environment: {environment:?}, venue: {venue}");

    let credential = Credential::resolve_for_deployment(None, None, None, deployment, environment)?
        .ok_or_else(|| anyhow::anyhow!("no {deployment:?} credentials in env"))?;

    log::info!(
        "Account: account_index={}, api_key_index={}",
        credential.account_index(),
        credential.api_key_index(),
    );

    let registry = Arc::new(MarketRegistry::new_with_venue_and_settlement_currency(
        venue,
        target.settlement_currency(),
    ));

    let raw_http = LighterRawHttpClient::new(environment, Some(target.http_url()), 30, None)?;
    let http = LighterHttpClient::from_raw_with_registry(raw_http, Arc::clone(&registry));
    http.verify_ecdsa_api_key(Some(&credential)).await?;

    let mut ws = LighterWebSocketClient::new(
        Some(target.ws_url()),
        environment,
        Arc::clone(&registry),
        TransportBackend::Tungstenite,
        30,
        Duration::from_secs(DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS),
        None,
    );

    let instruments = http
        .request_instruments()
        .await
        .context("failed to bootstrap Lighter instruments")?;

    let ws_cache: Vec<_> = instruments
        .iter()
        .filter_map(|i| {
            let id = i.id();
            registry.market_index(&id).map(|idx| (idx, i.clone()))
        })
        .collect();

    ws.cache_instruments(ws_cache);
    log::info!("Bootstrapped {} markets", registry.len());

    let nonce_mgr = NonceManager::default();
    let next_nonce = http
        .get_next_nonce(credential.account_index(), credential.api_key_index())
        .await
        .context("failed to refresh Lighter nonce")?;
    nonce_mgr.refresh(
        credential.account_index(),
        credential.api_key_index(),
        next_nonce.nonce,
    );
    log::info!("Nonce baseline: {}", next_nonce.nonce);

    ws.connect().await?;
    let account_id = AccountId::new(format!("{venue}-FLATTEN-001"));
    ws.set_execution_context(account_id, credential.account_index())
        .await?;
    let auth = build_auth_token_for(&credential)?;
    ws.subscribe_account(
        LighterWsChannel::AccountAllPositions(credential.account_index()),
        auth,
    )
    .await?;

    let mut summary = FlattenSummary::default();
    match cancel_all_orders(&ws, &credential, &nonce_mgr, chain_id).await {
        Ok(()) => summary.cancellation_submitted = true,
        Err(e) => record_failure(
            &mut summary,
            format!("account-wide cancellation failed: {e}"),
        ),
    }

    log::info!("Waiting up to {POSITION_WAIT:?} for account_all_positions snapshot...");
    let snapshot = wait_for_authoritative_positions(&mut ws, &registry, POSITION_WAIT).await;
    if !matches!(&snapshot, PositionSnapshotOutcome::Complete(_)) {
        record_failure(&mut summary, snapshot.description());
    }

    let positions = snapshot.reports();
    if positions.is_empty() {
        log::info!("No open positions in the account snapshot");
    } else {
        log::info!("Closing {} position(s)", positions.len());

        let command = FlattenCommand {
            http: &http,
            ws: &mut ws,
            credential: &credential,
            nonce_mgr: &nonce_mgr,
            registry: &registry,
            instruments: &instruments,
            chain_id,
        };

        if tokio::time::timeout(
            CLOSE_TIMEOUT,
            close_positions(&command, &positions, &mut summary),
        )
        .await
        .is_err()
        {
            record_failure(&mut summary, "position close pass timed out".to_string());
        }
    }

    tokio::time::sleep(SETTLE_WAIT).await;
    let result = finish_flatten(&summary);

    let disconnect_error = ws.disconnect().await.err();
    log::info!(
        "Flatten summary: cancellation_submitted={}, closes_submitted={}",
        summary.cancellation_submitted,
        summary.closes_submitted,
    );

    if let Err(e) = result {
        return Err(match disconnect_error {
            Some(shutdown) => e.context(format!("WebSocket shutdown also failed: {shutdown}")),
            None => e,
        });
    }

    if let Some(e) = disconnect_error {
        anyhow::bail!("flatten succeeded but WebSocket shutdown failed: {e}");
    }

    log::info!("Cancellation and position close requests submitted");
    Ok(())
}

#[derive(Debug, Default)]
struct FlattenSummary {
    cancellation_submitted: bool,
    closes_submitted: usize,
    failures: Vec<String>,
}

#[derive(Debug)]
enum PositionSnapshotOutcome {
    Complete(Vec<PositionStatusReport>),
    TimedOut {
        partial: Vec<PositionStatusReport>,
        skipped_market_ids: Vec<i64>,
    },
    StreamEnded {
        partial: Vec<PositionStatusReport>,
        skipped_market_ids: Vec<i64>,
    },
}

impl PositionSnapshotOutcome {
    fn description(&self) -> String {
        match self {
            Self::Complete(reports) if reports.is_empty() => {
                "authoritative flat position snapshot".to_string()
            }
            Self::Complete(reports) => {
                format!(
                    "authoritative position snapshot with {} open row(s)",
                    reports.len()
                )
            }
            Self::TimedOut {
                partial,
                skipped_market_ids,
            } => format!(
                "position snapshot timed out with {} partial row(s) and skipped markets {skipped_market_ids:?}",
                partial.len()
            ),
            Self::StreamEnded {
                partial,
                skipped_market_ids,
            } => format!(
                "position stream ended with {} partial row(s) and skipped markets {skipped_market_ids:?}",
                partial.len()
            ),
        }
    }

    fn reports(self) -> Vec<PositionStatusReport> {
        match self {
            Self::Complete(reports)
            | Self::TimedOut {
                partial: reports, ..
            }
            | Self::StreamEnded {
                partial: reports, ..
            } => reports,
        }
    }
}

struct FlattenCommand<'a> {
    http: &'a LighterHttpClient,
    ws: &'a mut LighterWebSocketClient,
    credential: &'a Credential,
    nonce_mgr: &'a NonceManager,
    registry: &'a MarketRegistry,
    instruments: &'a [InstrumentAny],
    chain_id: u32,
}

impl FlattenCommand<'_> {
    async fn close_position(&self, position: &PositionStatusReport) -> anyhow::Result<()> {
        let market_id = self
            .registry
            .market_index(&position.instrument_id)
            .ok_or_else(|| {
                anyhow::anyhow!("no market_index for position {}", position.instrument_id)
            })?;

        let instrument = self
            .instruments
            .iter()
            .find(|instrument| instrument.id() == position.instrument_id)
            .ok_or_else(|| {
                anyhow::anyhow!("no instrument for position {}", position.instrument_id)
            })?;

        let quantity = position.quantity.as_decimal();
        if quantity.is_zero() {
            return Ok(());
        }

        let base_amount = base_ticks(quantity, instrument.size_precision()).ok_or_else(|| {
            anyhow::anyhow!(
                "position {} quantity {} is not in size ticks",
                position.instrument_id,
                quantity
            )
        })?;

        let is_ask = matches!(position.position_side, PositionSide::Long);
        let crossing_price =
            fetch_crossing_price(self.http, market_id, instrument.price_precision(), is_ask)
                .await?;

        log::info!(
            "{}: {} {} (base_ticks={base_amount}, crossing_price={crossing_price})",
            position.instrument_id,
            if is_ask { "SELL" } else { "BUY " },
            position.quantity,
        );
        close_one_position(
            self.ws,
            self.credential,
            self.nonce_mgr,
            self.chain_id,
            market_id,
            base_amount,
            is_ask,
            crossing_price,
        )
        .await
    }
}

async fn close_positions(
    command: &FlattenCommand<'_>,
    positions: &[PositionStatusReport],
    summary: &mut FlattenSummary,
) {
    let mut closed_markets = HashSet::new();

    for position in positions {
        let Some(market_id) = command.registry.market_index(&position.instrument_id) else {
            record_failure(
                summary,
                format!("cannot close {}: no market_index", position.instrument_id),
            );
            continue;
        };

        if !closed_markets.insert(market_id) {
            record_failure(
                summary,
                format!("duplicate position rows resolved to market_id={market_id}"),
            );
            continue;
        }

        match command.close_position(position).await {
            Ok(()) => summary.closes_submitted += 1,
            Err(e) => record_failure(
                summary,
                format!("close failed for {}: {e}", position.instrument_id),
            ),
        }
    }
}

fn finish_flatten(summary: &FlattenSummary) -> anyhow::Result<()> {
    if summary.failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("flatten incomplete: {}", summary.failures.join("; "))
    }
}

fn record_failure(summary: &mut FlattenSummary, failure: String) {
    log::warn!("{failure}");
    summary.failures.push(failure);
}

async fn fetch_crossing_price(
    http: &LighterHttpClient,
    market_id: i64,
    price_decimals: u8,
    is_ask: bool,
) -> anyhow::Result<u32> {
    let query = LighterOrderBookDetailsQuery {
        market_id: Some(market_id),
        filter: None,
    };

    let details = http
        .get_order_book_details(&query)
        .await
        .map_err(|e| anyhow::anyhow!("order book fetch failed for market_id={market_id}: {e}"))?;
    let ob = details
        .order_book_details
        .first()
        .ok_or_else(|| anyhow::anyhow!("order book was empty for market_id={market_id}"))?;
    let last = ob.last_trade_price;

    let slip = if is_ask {
        Decimal::new(99, 2) // 0.99 (SELL 1% below)
    } else {
        Decimal::new(101, 2) // 1.01 (BUY 1% above)
    };

    let crossing = last * slip;
    let scaled = crossing * Decimal::from(10_i64.pow(u32::from(price_decimals)));
    let int_str = scaled.trunc().to_string();
    int_str.parse::<u32>().map_err(|e| {
        anyhow::anyhow!("crossing price {int_str} is invalid for market_id={market_id}: {e}")
    })
}

fn read_selection<T>(name: &str) -> anyhow::Result<T>
where
    T: Default + FromStr,
    T::Err: Display,
{
    match std::env::var(name) {
        Ok(value) => parse_selection(name, Some(&value)),
        Err(std::env::VarError::NotPresent) => parse_selection(name, None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(anyhow::anyhow!("{name} must contain valid Unicode"))
        }
    }
}

fn parse_selection<T>(name: &str, value: Option<&str>) -> anyhow::Result<T>
where
    T: Default + FromStr,
    T::Err: Display,
{
    value.map_or_else(
        || Ok(T::default()),
        |value| {
            value
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid {name}={value:?}: {e}"))
        },
    )
}

fn base_ticks(qty: Decimal, decimals: u8) -> Option<i64> {
    let scaled = qty * Decimal::from(10_i64.pow(u32::from(decimals)));
    if !scaled.fract().is_zero() {
        return None;
    }

    scaled.trunc().to_string().parse::<i64>().ok()
}

async fn cancel_all_orders(
    ws: &LighterWebSocketClient,
    credential: &Credential,
    nonce_mgr: &NonceManager,
    chain_id: u32,
) -> anyhow::Result<()> {
    let signer = credential.tx_signer()?;
    let context = build_context(credential, nonce_mgr)?;

    let tx = CancelAllOrdersTxInfo {
        context,
        time_in_force: LighterCancelAllTimeInForce::Immediate as u8,
        scheduled_time_ms: 0,
        skip_nonce: 0,
        cancel_all_market_index: None,
    };

    let signed = signer.sign(&tx, chain_id)?;
    let tx_info =
        serde_json::value::RawValue::from_string(TxInfoJson::cancel_all_orders(&tx, &signed)?)?;
    ws.send_tx(LighterTxType::CancelAllOrders as u8, tx_info)
        .await?;
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "one-off operational script")]
async fn close_one_position(
    ws: &LighterWebSocketClient,
    credential: &Credential,
    nonce_mgr: &NonceManager,
    chain_id: u32,
    market_index: i64,
    base_amount: i64,
    is_ask: bool,
    crossing_price: u32,
) -> anyhow::Result<()> {
    let signer = credential.tx_signer()?;
    let context = build_context(credential, nonce_mgr)?;

    let order = OrderInfo {
        market_index,
        client_order_index: fresh_client_order_index(),
        base_amount,
        price: crossing_price,
        is_ask,
        order_type: LighterOrderType::Limit as u8,
        time_in_force: LighterTimeInForce::ImmediateOrCancel as u8,
        reduce_only: true,
        trigger_price: 0,
        order_expiry: 0,
    };

    let tx = CreateOrderTxInfo {
        context,
        order,
        attributes: L2TxAttributes::default(),
    };

    let signed = signer.sign(&tx, chain_id)?;
    let tx_info =
        serde_json::value::RawValue::from_string(TxInfoJson::create_order(&tx, &signed)?)?;
    ws.send_tx(LighterTxType::CreateOrder as u8, tx_info)
        .await?;
    Ok(())
}

fn build_context(credential: &Credential, nonce_mgr: &NonceManager) -> anyhow::Result<TxContext> {
    let nonce = nonce_mgr
        .next_nonce(credential.account_index(), credential.api_key_index())
        .map_err(|e| anyhow::anyhow!("nonce alloc: {e}"))?;
    let now_ms = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis()) as i64;
    Ok(TxContext {
        account_index: credential.account_index(),
        api_key_index: credential.api_key_index(),
        nonce,
        expired_at: now_ms + DEFAULT_TX_EXPIRY_MS,
    })
}

fn fresh_client_order_index() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static COUNTER: AtomicI64 = AtomicI64::new(0);
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let bump = COUNTER.fetch_add(1, Ordering::Relaxed);
    // Lighter rejects client_order_index above 2^31-1 with `21727
    // invalid client order index`; mask to 31 positive bits so the
    // close-position IOC frames the venue accepts.
    i64::from((seed.wrapping_add(bump)) as u32 & 0x7fff_ffff)
}

async fn wait_for_authoritative_positions(
    source: &mut LighterWebSocketClient,
    registry: &MarketRegistry,
    timeout: Duration,
) -> PositionSnapshotOutcome {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut partial = Vec::new();
    let mut skipped = HashSet::new();

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return incomplete_position_snapshot(partial, skipped, true);
        }

        let message = match tokio::time::timeout(remaining, source.next_event()).await {
            Ok(Some(message)) => message,
            Ok(None) => return incomplete_position_snapshot(partial, skipped, false),
            Err(_) => return incomplete_position_snapshot(partial, skipped, true),
        };

        match message {
            NautilusWsMessage::PositionSnapshot {
                reports,
                skipped_market_ids,
            } if skipped_market_ids.is_empty() => {
                return PositionSnapshotOutcome::Complete(reports);
            }
            NautilusWsMessage::PositionSnapshot {
                reports,
                skipped_market_ids,
            } => {
                apply_position_snapshot(&mut partial, reports, &skipped_market_ids);
                skipped.extend(skipped_market_ids);
            }
            NautilusWsMessage::PositionUpdate {
                reports,
                closed_market_ids,
                skipped_market_ids,
            } => {
                let closed: Vec<_> = closed_market_ids
                    .iter()
                    .filter_map(|market_id| registry.instrument_id(*market_id))
                    .collect();
                apply_position_update(&mut partial, reports, &closed);
                skipped.extend(skipped_market_ids);
            }
            _ => {}
        }
    }
}

fn incomplete_position_snapshot(
    partial: Vec<PositionStatusReport>,
    skipped: HashSet<i64>,
    timed_out: bool,
) -> PositionSnapshotOutcome {
    let mut skipped_market_ids: Vec<_> = skipped.into_iter().collect();
    skipped_market_ids.sort_unstable();

    if timed_out {
        PositionSnapshotOutcome::TimedOut {
            partial,
            skipped_market_ids,
        }
    } else {
        PositionSnapshotOutcome::StreamEnded {
            partial,
            skipped_market_ids,
        }
    }
}

fn apply_position_snapshot(
    latest: &mut Vec<PositionStatusReport>,
    reports: Vec<PositionStatusReport>,
    skipped_market_ids: &[i64],
) {
    if skipped_market_ids.is_empty() {
        *latest = reports;
        return;
    }

    for report in reports {
        latest.retain(|r| r.instrument_id != report.instrument_id);
        latest.push(report);
    }
}

fn apply_position_update(
    latest: &mut Vec<PositionStatusReport>,
    reports: Vec<PositionStatusReport>,
    closed: &[InstrumentId],
) {
    latest.retain(|report| !closed.contains(&report.instrument_id));
    for report in reports {
        latest.retain(|prior| prior.instrument_id != report.instrument_id);
        latest.push(report);
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_model::{identifiers::InstrumentId, types::Quantity};
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::default(None, LighterDeployment::Lighter)]
    #[case::lighter(Some("lighter"), LighterDeployment::Lighter)]
    #[case::robinhood(Some("Robinhood"), LighterDeployment::Robinhood)]
    fn parse_deployment_selection(
        #[case] value: Option<&str>,
        #[case] expected: LighterDeployment,
    ) {
        let result: LighterDeployment = parse_selection("LIGHTER_DEPLOYMENT", value).unwrap();

        assert_eq!(result, expected);
    }

    #[rstest]
    #[case::default(None, LighterEnvironment::Mainnet)]
    #[case::mainnet(Some("mainnet"), LighterEnvironment::Mainnet)]
    #[case::testnet(Some("Testnet"), LighterEnvironment::Testnet)]
    fn parse_environment_selection(
        #[case] value: Option<&str>,
        #[case] expected: LighterEnvironment,
    ) {
        let result: LighterEnvironment = parse_selection("LIGHTER_ENVIRONMENT", value).unwrap();

        assert_eq!(result, expected);
    }

    #[rstest]
    fn parse_selection_rejects_unknown_value() {
        let e = parse_selection::<LighterDeployment>("LIGHTER_DEPLOYMENT", Some("unknown"))
            .unwrap_err();

        assert_eq!(
            e.to_string(),
            "invalid LIGHTER_DEPLOYMENT=\"unknown\": Matching variant not found",
        );
    }

    #[rstest]
    #[case::complete_snapshot_replaces_latest(
        vec![("ETH-PERP.LIGHTER", "1.0"), ("BTC-PERP.LIGHTER", "2.0")],
        vec![("DOGE-PERP.LIGHTER", "3.0")],
        vec![],
        vec![("DOGE-PERP.LIGHTER", "3.0")],
    )]
    #[case::incomplete_snapshot_retains_skipped_markets(
        vec![("ETH-PERP.LIGHTER", "1.0"), ("BTC-PERP.LIGHTER", "2.0")],
        vec![("ETH-PERP.LIGHTER", "3.0")],
        vec![1],
        vec![("BTC-PERP.LIGHTER", "2.0"), ("ETH-PERP.LIGHTER", "3.0")],
    )]
    fn apply_position_snapshot_matrix(
        #[case] prior: Vec<(&str, &str)>,
        #[case] reports: Vec<(&str, &str)>,
        #[case] skipped_market_ids: Vec<i64>,
        #[case] expected: Vec<(&str, &str)>,
    ) {
        let mut latest = position_reports(prior);

        apply_position_snapshot(&mut latest, position_reports(reports), &skipped_market_ids);

        let expected: Vec<_> = expected
            .into_iter()
            .map(|(instrument_id, quantity)| (instrument_id.to_string(), quantity.to_string()))
            .collect();
        assert_eq!(summarize_positions(latest), expected);
    }

    #[rstest]
    #[case::empty_update_retains_latest(
        vec![("ETH-PERP.LIGHTER", "1.0"), ("BTC-PERP.LIGHTER", "2.0")],
        vec![],
        vec![],
        vec![("BTC-PERP.LIGHTER", "2.0"), ("ETH-PERP.LIGHTER", "1.0")],
    )]
    #[case::partial_update_merges_and_closes(
        vec![("ETH-PERP.LIGHTER", "1.0"), ("BTC-PERP.LIGHTER", "2.0")],
        vec![("ETH-PERP.LIGHTER", "3.0")],
        vec!["BTC-PERP.LIGHTER"],
        vec![("ETH-PERP.LIGHTER", "3.0")],
    )]
    fn apply_position_update_matrix(
        #[case] prior: Vec<(&str, &str)>,
        #[case] reports: Vec<(&str, &str)>,
        #[case] closed: Vec<&str>,
        #[case] expected: Vec<(&str, &str)>,
    ) {
        let mut latest = position_reports(prior);
        let closed: Vec<_> = closed.into_iter().map(InstrumentId::from).collect();

        apply_position_update(&mut latest, position_reports(reports), &closed);

        let expected: Vec<_> = expected
            .into_iter()
            .map(|(instrument_id, quantity)| (instrument_id.to_string(), quantity.to_string()))
            .collect();
        assert_eq!(summarize_positions(latest), expected);
    }

    #[rstest]
    #[case::timed_out(
        true,
        "position snapshot timed out with 1 partial row(s) and skipped markets [3, 7]"
    )]
    #[case::stream_ended(
        false,
        "position stream ended with 1 partial row(s) and skipped markets [3, 7]"
    )]
    fn incomplete_position_snapshot_retains_partial_state(
        #[case] timed_out: bool,
        #[case] expected_description: &str,
    ) {
        let outcome = incomplete_position_snapshot(
            position_reports(vec![("ETH-PERP.LIGHTER", "1.0")]),
            HashSet::from([7, 3]),
            timed_out,
        );

        assert_eq!(outcome.description(), expected_description);
        assert_eq!(
            summarize_positions(outcome.reports()),
            vec![("ETH-PERP.LIGHTER".to_string(), "1.0".to_string())]
        );
    }

    fn position_reports(rows: Vec<(&str, &str)>) -> Vec<PositionStatusReport> {
        rows.into_iter()
            .map(|(instrument_id, quantity)| position_report(instrument_id, quantity))
            .collect()
    }

    fn position_report(instrument_id: &str, quantity: &str) -> PositionStatusReport {
        PositionStatusReport::new(
            AccountId::new("LIGHTER-TEST-001"),
            InstrumentId::from(instrument_id),
            PositionSide::Long,
            Quantity::from(quantity),
            UnixNanos::default(),
            UnixNanos::default(),
            Some(UUID4::new()),
            None,
            None,
        )
    }

    fn summarize_positions(mut reports: Vec<PositionStatusReport>) -> Vec<(String, String)> {
        reports.sort_by_key(|report| report.instrument_id);
        reports
            .into_iter()
            .map(|report| {
                (
                    report.instrument_id.to_string(),
                    report.quantity.to_string(),
                )
            })
            .collect()
    }
}
