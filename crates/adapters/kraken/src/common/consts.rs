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

//! Core constants shared across the Kraken adapter components.

use std::{num::NonZeroU32, sync::LazyLock};

use nautilus_model::identifiers::{ClientId, Venue};
use nautilus_network::ratelimiter::quota::Quota;
use ustr::Ustr;

/// Venue identifier string.
pub const KRAKEN: &str = "KRAKEN";

/// Static venue instance.
pub static KRAKEN_VENUE: LazyLock<Venue> = LazyLock::new(|| Venue::new(Ustr::from(KRAKEN)));

/// Static client ID instance.
pub static KRAKEN_CLIENT_ID: LazyLock<ClientId> =
    LazyLock::new(|| ClientId::new(Ustr::from(KRAKEN)));

// API Partner integration identifier
pub const NAUTILUS_KRAKEN_BROKER_ID: &str = "AA98 N84G GOPN GL6Y";

/// Maximum length of a Kraken Futures client order ID (`cliOrdId`), as the send-order API
/// documents it.
pub const KRAKEN_FUTURES_MAX_CLIENT_ORDER_ID_LEN: usize = 100;

// WebSocket-specific constants
pub const KRAKEN_PONG: &str = "pong";
pub const KRAKEN_WS_TOPIC_DELIMITER: char = '.';

// Spot API URLs (v2)
pub const KRAKEN_SPOT_HTTP_URL: &str = "https://api.kraken.com";
pub const KRAKEN_SPOT_WS_PUBLIC_URL: &str = "wss://ws.kraken.com/v2";
pub const KRAKEN_SPOT_WS_PRIVATE_URL: &str = "wss://ws-auth.kraken.com/v2";
pub const KRAKEN_SPOT_WS_L3_URL: &str = "wss://ws-l3.kraken.com/v2";

// Futures API URLs
pub const KRAKEN_FUTURES_HTTP_URL: &str = "https://futures.kraken.com";
pub const KRAKEN_FUTURES_WS_PUBLIC_URL: &str = "wss://uws.kraken.com/v2/public";
pub const KRAKEN_FUTURES_WS_URL: &str = "wss://futures.kraken.com/ws/v1";

// Demo URLs
pub const KRAKEN_FUTURES_DEMO_HTTP_URL: &str = "https://demo-futures.kraken.com";
pub const KRAKEN_FUTURES_DEMO_WS_URL: &str = "wss://demo-futures.kraken.com/ws/v1";

// Spot order flags (oflags parameter values)
pub const KRAKEN_OFLAG_POST_ONLY: &str = "post";
pub const KRAKEN_OFLAG_QUOTE_QUANTITY: &str = "viqc";

/// Kraken Futures WebSocket request rate limit: 100 requests per 1 second.
///
/// Set to 90/sec (10% margin below the documented 100/sec hard cap).
///
/// <https://docs.kraken.com/api/docs/guides/futures-rate-limits/#websocket-limits>
pub static KRAKEN_FUTURES_WS_SUBSCRIPTION_QUOTA: LazyLock<Quota> = LazyLock::new(|| {
    Quota::per_second(NonZeroU32::new(90).expect("non-zero")).expect("valid constant")
});

/// Kraken Spot WebSocket request rate limit (conservative).
///
/// The Spot WS message rate limit is dynamic and varies depending on system load.
/// No fixed number is documented - the server returns `{"Error": "Exceeded msg rate"}`
/// when exceeded. This conservative quota should avoid hitting the limit under normal use.
///
/// <https://docs.kraken.com/api/docs/guides/spot-ratelimits>
pub static KRAKEN_SPOT_WS_SUBSCRIPTION_QUOTA: LazyLock<Quota> = LazyLock::new(|| {
    Quota::per_second(NonZeroU32::new(20).expect("non-zero"))
        .expect("valid constant")
        .allow_burst(NonZeroU32::new(10).expect("non-zero"))
});

// Kraken has refused Unified requests near 25 per second without identifying which request
// failed. Unanswered trade and ticker subscriptions retry after a timeout.
pub(crate) static KRAKEN_UNIFIED_WS_SUBSCRIPTION_QUOTA: LazyLock<Quota> = LazyLock::new(|| {
    Quota::per_second(NonZeroU32::new(15).expect("non-zero"))
        .expect("valid constant")
        .allow_burst(NonZeroU32::new(5).expect("non-zero"))
});

/// Kraken Spot WebSocket order rate limit (conservative).
///
/// Shares the same dynamic connection-level message budget as subscriptions.
/// The matching engine enforces additional per-pair rate limits with decay
/// (thresholds: 60 Starter / 125 Intermediate / 180 Pro).
///
/// <https://docs.kraken.com/api/docs/guides/spot-ratelimits>
pub static KRAKEN_SPOT_WS_ORDER_QUOTA: LazyLock<Quota> = LazyLock::new(|| {
    Quota::per_second(NonZeroU32::new(10).expect("non-zero"))
        .expect("valid constant")
        .allow_burst(NonZeroU32::new(10).expect("non-zero"))
});

/// Pre-interned rate limit key for WebSocket subscription operations.
pub static KRAKEN_RATE_LIMIT_KEY_SUBSCRIPTION: LazyLock<[Ustr; 1]> =
    LazyLock::new(|| [Ustr::from("subscription")]);

/// Pre-interned rate limit key for WebSocket order operations.
pub static KRAKEN_RATE_LIMIT_KEY_ORDER: LazyLock<[Ustr; 1]> =
    LazyLock::new(|| [Ustr::from("order")]);

// Post-only rejection reason strings
pub const KRAKEN_FUTURES_POST_ONLY_REJECT: &str = "post_order_failed_because_it_would_filled";
pub const KRAKEN_SPOT_POST_ONLY_REJECT: &str = "Post only order";
pub const KRAKEN_SPOT_POST_ONLY_ERROR: &str = "EOrder:Post only order";

/// Key under which a spot instrument carries Kraken's `altname` in its `info` map.
///
/// Present only when the altname differs from the `AssetPairs` key that is the instrument
/// `raw_symbol`, so a client fed through the cache APIs can index the alias without the
/// `AssetPairs` response.
pub(crate) const KRAKEN_ALTNAME_KEY: &str = "kraken_altname";

pub(crate) const KRAKEN_LEVERAGE_TIERS_KEY: &str = "kraken_leverage_tiers";

/// Instrument `info` key for the scale at which Kraken sends a Spot pair's prices on the wire.
///
/// `AssetPairs` declares it as `pair_decimals` when finer than the tick-size precision. For
/// tokenized assets, the WebSocket v2 `instrument` channel raises `price_precision` to
/// `max(ws_display_price_precision, tick_precision)` and records `ws_display_price_precision`
/// here whenever it differs from `price_precision` so L2 `book` checksums hash prices at the
/// venue's wire scale.
pub(crate) const KRAKEN_PAIR_DECIMALS_KEY: &str = "kraken_pair_decimals";

/// Instrument `info` key for the scale at which Kraken sends a Spot pair's quantities on the wire.
///
/// For tokenized assets, the WebSocket v2 `instrument` channel may report a `qty_precision`
/// coarser than REST `AssetPairs` `lot_decimals`. The instrument's `size_precision` stays at least
/// as fine as `lot_decimals` so historical `TradesHistory` fills retain their exact quantities,
/// while L2 `book` checksums hash quantities at this wire scale when present.
pub(crate) const KRAKEN_QTY_DECIMALS_KEY: &str = "kraken_qty_decimals";

/// Instrument `info` key storing the nanosecond timestamp of the latest Spot WebSocket v2
/// `instrument` confirmation for a tokenized asset's price display scale.
///
/// Kept independent of REST `ts_init` / `ts_event` so execution preserves newer WebSocket price
/// precision across REST refreshes without overwriting unconfirmed quantity fields.
pub(crate) const KRAKEN_WS_PRICE_TS_KEY: &str = "kraken_ws_price_ts";

/// Instrument `info` key storing the nanosecond timestamp of the latest Spot WebSocket v2
/// `instrument` confirmation for a tokenized asset's quantity precision/increment.
///
/// Kept independent of REST `ts_init` / `ts_event` so execution preserves newer WebSocket quantity
/// precision across REST refreshes without overwriting unconfirmed price fields.
pub(crate) const KRAKEN_WS_QTY_TS_KEY: &str = "kraken_ws_qty_ts";
