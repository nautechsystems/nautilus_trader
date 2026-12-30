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

//! Unified account-state reconciler for Lighter.
//!
//! Lighter publishes the account-state inputs across two WS streams:
//!
//! - `account_all_assets`: per-asset spot `balance`, spot `locked_balance`,
//!   and perp `margin_balance` (collateral pledged to the perp side).
//! - `user_stats`: perp-account rollup (`collateral`, `available_balance`,
//!   `margin_usage`).
//!
//! Both share the same `account_id` and both legitimately update
//! `AccountState`. Emitting one per stream produces flip-flopping balances,
//! because each `AccountState` replaces the account's balances and margins
//! wholesale. This reconciler holds the latest snapshot of each input and
//! emits **one merged `AccountState`** per update from either source.
//!
//! Output contract:
//! - `AccountType::Margin`.
//! - `base_currency = None`: the account holds multiple spot currencies.
//! - `balances`: one `AccountBalance` per asset reported by
//!   `account_all_assets`, with `total = balance + margin_balance` and
//!   `free = total - locked_balance`. Settlement-currency free is also capped at
//!   `max(user_stats.available_balance, 0)`. The remainder is `locked`.
//! - `margins`: one cross-margin balance in the deployment settlement currency, with
//!   `instrument_id=None` and `initial = max(collateral - available_balance, 0)`.
//!
//! Emission gate: the reconciler refuses to emit until BOTH streams have
//! delivered at least one frame. This prevents emitting half-formed state
//! during startup that would then immediately flip when the other stream
//! lands.

use std::collections::BTreeMap;

use ahash::AHashMap;
use nautilus_core::UnixNanos;
use nautilus_model::{
    events::AccountState,
    identifiers::AccountId,
    types::{AccountBalance, Currency},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use super::{
    messages::{LighterAsset, LighterUserStats},
    parse::{
        account_balance_from_lighter_asset, build_unified_account_state,
        margin_balance_from_user_stats_with_currency,
    },
};

/// In-handler snapshot store for the two account-state input streams.
///
/// `assets` is keyed by the venue's asset-id string (matches the wire's
/// outer map key in `account_all_assets`). Updates upsert per-key so a
/// delta-style frame that touches only the settlement asset doesn't wipe out a previously
/// known asset entry. Lighter sends full snapshots in practice today, but
/// the upsert semantics keep us correct if that ever changes.
#[derive(Debug)]
pub(crate) struct LighterAccountStateReconciler {
    assets: BTreeMap<Ustr, LighterAsset>,
    user_stats: Option<LighterUserStats>,
    assets_seen: bool,
    settlement_currency: Currency,
}

impl Default for LighterAccountStateReconciler {
    fn default() -> Self {
        Self::new()
    }
}

impl LighterAccountStateReconciler {
    pub(crate) fn new() -> Self {
        Self::new_with_settlement_currency(Currency::get_or_create_crypto("USDC"))
    }

    pub(crate) fn new_with_settlement_currency(settlement_currency: Currency) -> Self {
        Self {
            assets: BTreeMap::new(),
            user_stats: None,
            assets_seen: false,
            settlement_currency,
        }
    }

    /// Clear all cached state. Use before re-subscribing on a new WS
    /// session so the next emission reflects only fresh frames.
    pub(crate) fn reset(&mut self) {
        self.assets.clear();
        self.user_stats = None;
        self.assets_seen = false;
    }

    /// Update the asset snapshot from an `account_all_assets` frame.
    ///
    /// Upsert per-key: each entry in `assets` overwrites any prior entry
    /// with the same key; keys absent from this frame are retained.
    pub(crate) fn update_assets(&mut self, assets: &AHashMap<Ustr, LighterAsset>) {
        for (key, asset) in assets {
            self.assets.insert(*key, asset.clone());
        }

        self.assets_seen = true;
    }

    /// Update the perp-rollup snapshot from a `user_stats` frame.
    pub(crate) fn update_user_stats(&mut self, stats: &LighterUserStats) {
        self.user_stats = Some(stats.clone());
    }

    /// Build the unified [`AccountState`] from the current snapshots.
    ///
    /// Returns `None` when either stream has not yet delivered. Returns
    /// `Some(Err)` if any per-asset balance or the margin balance fails
    /// to construct (negative numbers, currency mismatch, etc).
    pub(crate) fn build_state(
        &self,
        account_id: AccountId,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> Option<anyhow::Result<AccountState>> {
        if !self.assets_seen {
            return None;
        }

        let stats = self.user_stats.as_ref()?;

        let mut balances = Vec::with_capacity(self.assets.len());

        for asset in self.assets.values() {
            let mut balance = match account_balance_from_lighter_asset(asset) {
                Ok(balance) => balance,
                Err(e) => return Some(Err(e)),
            };

            if balance.currency == self.settlement_currency {
                let free = stats
                    .available_balance
                    .max(Decimal::ZERO)
                    .min(balance.free.as_decimal());

                balance = match AccountBalance::from_total_and_free(
                    balance.total.as_decimal(),
                    free,
                    balance.currency,
                ) {
                    Ok(balance) => balance,
                    Err(e) => return Some(Err(e.into())),
                };
            }

            balances.push(balance);
        }

        let margin =
            match margin_balance_from_user_stats_with_currency(stats, self.settlement_currency) {
                Ok(margin) => Some(margin),
                Err(e) => return Some(Err(e)),
            };

        Some(Ok(build_unified_account_state(
            balances, margin, account_id, ts_event, ts_init,
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use nautilus_model::{
        enums::AccountType,
        identifiers::AccountId,
        types::{Currency, Money},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::*;
    use crate::websocket::messages::LighterUserStats;

    fn account_id() -> AccountId {
        AccountId::from("LIGHTER-728422")
    }

    fn asset_map(asset: LighterAsset) -> AHashMap<Ustr, LighterAsset> {
        let mut map = AHashMap::new();
        map.insert(Ustr::from(&asset.asset_id.to_string()), asset);
        map
    }

    fn usdc_asset(spot: &str, locked: &str, perp: &str) -> LighterAsset {
        LighterAsset {
            symbol: Ustr::from("USDC"),
            asset_id: 3,
            balance: Decimal::from_str(spot).unwrap(),
            locked_balance: Decimal::from_str(locked).unwrap(),
            margin_balance: Decimal::from_str(perp).unwrap(),
            margin_mode: Ustr::from("disabled"),
            multiplier: None,
        }
    }

    fn user_stats(collateral: &str, available: &str, margin_usage: &str) -> LighterUserStats {
        LighterUserStats {
            account_trading_mode: 0,
            available_balance: Decimal::from_str(available).unwrap(),
            buying_power: Decimal::ZERO,
            collateral: Decimal::from_str(collateral).unwrap(),
            leverage: Decimal::ZERO,
            margin_usage: Decimal::from_str(margin_usage).unwrap(),
            portfolio_value: Decimal::from_str(collateral).unwrap(),
            cross_stats: None,
            total_stats: None,
        }
    }

    #[rstest]
    fn reconciler_refuses_emit_until_both_streams_seen() {
        let mut assets_first = LighterAccountStateReconciler::new();
        assert!(
            assets_first
                .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
                .is_none()
        );

        // Only assets so far: still no emit.
        assets_first.update_assets(&asset_map(usdc_asset("10.0", "0.0", "40.0")));
        assert!(
            assets_first
                .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
                .is_none()
        );

        // user_stats lands: emit unblocked.
        assets_first.update_user_stats(&user_stats("40.0", "40.0", "0.0"));
        let state = assets_first
            .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
            .expect("ready")
            .expect("ok");
        assert_eq!(state.account_type, AccountType::Margin);

        // Symmetric check: only user_stats without assets must also withhold emission.
        let mut stats_first = LighterAccountStateReconciler::new();
        stats_first.update_user_stats(&user_stats("40.0", "40.0", "0.0"));
        assert!(
            stats_first
                .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
                .is_none()
        );

        stats_first.update_assets(&asset_map(usdc_asset("10.0", "0.0", "40.0")));
        let state = stats_first
            .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
            .expect("ready after assets arrive")
            .expect("ok");
        assert_eq!(state.account_type, AccountType::Margin);
    }

    #[rstest]
    fn reconciler_emission_is_stream_order_invariant() {
        // Assets-first-then-stats and stats-first-then-assets must both
        // produce the same merged state.
        let mut r1 = LighterAccountStateReconciler::new();
        r1.update_assets(&asset_map(usdc_asset("10.0", "0.0", "40.0")));
        r1.update_user_stats(&user_stats("40.0", "40.0", "0.0"));
        let s1 = r1
            .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
            .expect("ready")
            .expect("ok");

        let mut r2 = LighterAccountStateReconciler::new();
        r2.update_user_stats(&user_stats("40.0", "40.0", "0.0"));
        r2.update_assets(&asset_map(usdc_asset("10.0", "0.0", "40.0")));
        let s2 = r2
            .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
            .expect("ready")
            .expect("ok");

        assert_eq!(s1.balances, s2.balances);
        assert_eq!(s1.margins, s2.margins);
        assert_eq!(s1.account_type, s2.account_type);
        assert_eq!(s1.base_currency, s2.base_currency);
    }

    #[rstest]
    fn reconciler_merges_spot_and_perp_into_one_balance() {
        // Total includes spot funds, while venue availability bounds funding checks
        let mut r = LighterAccountStateReconciler::new();
        r.update_assets(&asset_map(usdc_asset("10.0", "0.0", "40.0")));
        r.update_user_stats(&user_stats("40.0", "40.0", "0.0"));

        let state = r
            .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
            .expect("ready")
            .expect("ok");

        let usdc = Currency::get_or_create_crypto("USDC");
        assert_eq!(state.base_currency, None);
        assert_eq!(state.balances.len(), 1);
        let bal = &state.balances[0];
        assert_eq!(bal.currency, usdc);
        assert_eq!(bal.total, Money::from("50.000000 USDC"));
        assert_eq!(bal.locked, Money::from("10 USDC"));
        assert_eq!(bal.free, Money::from("40.000000 USDC"));

        assert_eq!(state.margins.len(), 1);
        let margin = &state.margins[0];
        assert_eq!(margin.currency, usdc);
        assert_eq!(margin.initial, Money::from("0 USDC"));
        assert!(margin.instrument_id.is_none());
    }

    #[rstest]
    fn reconciler_tracks_position_open_via_user_stats_drift() {
        // Venue availability reserves the position margin in the settlement balance
        let mut r = LighterAccountStateReconciler::new();
        r.update_assets(&asset_map(usdc_asset("10.0", "0.0", "40.0")));
        r.update_user_stats(&user_stats("40.0", "35.0", "12.50"));

        let state = r
            .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
            .expect("ready")
            .expect("ok");

        let bal = &state.balances[0];
        assert_eq!(bal.total, Money::from("50.000000 USDC"));
        assert_eq!(bal.locked, Money::from("15 USDC"));
        assert_eq!(bal.free, Money::from("35.000000 USDC"));

        let margin = &state.margins[0];
        assert_eq!(margin.initial, Money::from("5.000000 USDC"));
        assert_eq!(margin.maintenance, Money::from("0 USDC"));
    }

    #[rstest]
    #[case::reserved("250", "25", "250")]
    #[case::zero("0", "25", "0")]
    #[case::negative("-15", "25", "0")]
    #[case::spot_locked("995", "25", "975")]
    #[case::above_total("1200", "0", "1000")]
    fn reconciler_bounds_settlement_free_by_venue_availability(
        #[values(Currency::USDC(), Currency::USDG())] currency: Currency,
        #[case] available: &str,
        #[case] spot_locked: &str,
        #[case] expected_free: &str,
    ) {
        let mut r = LighterAccountStateReconciler::new_with_settlement_currency(currency);
        let mut asset = usdc_asset("100", spot_locked, "900");
        asset.symbol = Ustr::from(&currency.to_string());
        let mut assets = asset_map(asset);
        assets.insert(
            Ustr::from("1"),
            LighterAsset {
                symbol: Ustr::from("ETH"),
                asset_id: 1,
                balance: Decimal::from(7),
                locked_balance: Decimal::from(2),
                margin_balance: Decimal::ZERO,
                margin_mode: Ustr::from("disabled"),
                multiplier: None,
            },
        );

        r.update_assets(&assets);
        r.update_user_stats(&user_stats("1000", available, "75"));
        let state = r
            .build_state(account_id(), 1.into(), 2.into())
            .unwrap()
            .unwrap();
        let settlement = state
            .balances
            .iter()
            .find(|b| b.currency == currency)
            .unwrap();
        let free = Decimal::from_str(expected_free).unwrap();
        let expected =
            AccountBalance::from_total_and_free(Decimal::from(1000), free, currency).unwrap();
        let eth = state
            .balances
            .iter()
            .find(|b| b.currency == Currency::ETH())
            .unwrap();
        assert_eq!(state.balances.len(), 2);
        assert_eq!(*settlement, expected);
        assert_eq!(
            *eth,
            AccountBalance::new(
                Money::from("7 ETH"),
                Money::from("2 ETH"),
                Money::from("5 ETH")
            )
        );
        assert_eq!(state.margins.len(), 1);
        assert_eq!(state.margins[0].instrument_id, None);
        assert_eq!(state.margins[0].currency, currency);
        assert_eq!(
            state.margins[0].initial.as_decimal(),
            (Decimal::from(1000) - Decimal::from_str(available).unwrap()).max(Decimal::ZERO)
        );
        assert_eq!(state.margins[0].maintenance.as_decimal(), Decimal::ZERO);
    }

    #[rstest]
    fn reconciler_uses_configured_settlement_currency_for_margin() {
        let mut r = LighterAccountStateReconciler::new_with_settlement_currency(Currency::USDG());
        r.update_assets(&AHashMap::new());
        r.update_user_stats(&user_stats("40.0", "35.0", "12.50"));

        let state = r
            .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
            .expect("ready")
            .expect("ok");

        assert_eq!(state.margins.len(), 1);
        assert_eq!(state.margins[0].currency, Currency::from("USDG"));
        assert_eq!(state.margins[0].initial, Money::from("5.000000 USDG"));
    }

    #[rstest]
    fn reconciler_upserts_assets_preserves_unrelated_entries() {
        // ETH spot reported once; later USDC-only frame must not evict ETH.
        let mut first_frame = AHashMap::new();
        first_frame.insert(Ustr::from("3"), usdc_asset("10.0", "0.0", "40.0"));
        first_frame.insert(
            Ustr::from("1"),
            LighterAsset {
                symbol: Ustr::from("ETH"),
                asset_id: 1,
                balance: Decimal::from_str("2.5").unwrap(),
                locked_balance: Decimal::ZERO,
                margin_balance: Decimal::ZERO,
                margin_mode: Ustr::default(),
                multiplier: None,
            },
        );

        let mut r = LighterAccountStateReconciler::new();
        r.update_assets(&first_frame);
        r.update_user_stats(&user_stats("40.0", "40.0", "0.0"));

        let mut second_frame = AHashMap::new();
        second_frame.insert(Ustr::from("3"), usdc_asset("12.0", "0.0", "40.0"));
        r.update_assets(&second_frame);

        let state = r
            .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
            .expect("ready")
            .expect("ok");

        assert_eq!(state.balances.len(), 2);
        assert_eq!(state.balances[0].currency.code.as_str(), "ETH");
        assert_eq!(state.balances[0].total.as_decimal(), Decimal::new(25, 1));
        assert_eq!(state.balances[1].currency.code.as_str(), "USDC");
        assert_eq!(state.balances[1].total.as_decimal(), Decimal::new(52, 0));
    }

    #[rstest]
    fn reconciler_reset_clears_snapshots() {
        let mut r = LighterAccountStateReconciler::new();
        let mut initial_assets = asset_map(usdc_asset("10.0", "0.0", "40.0"));
        initial_assets.insert(
            Ustr::from("1"),
            LighterAsset {
                symbol: Ustr::from("ETH"),
                asset_id: 1,
                balance: Decimal::from_str("2.5").unwrap(),
                locked_balance: Decimal::ZERO,
                margin_balance: Decimal::ZERO,
                margin_mode: Ustr::from("disabled"),
                multiplier: None,
            },
        );

        r.update_assets(&initial_assets);
        r.update_user_stats(&user_stats("40.0", "40.0", "0.0"));
        assert!(
            r.build_state(account_id(), UnixNanos::default(), UnixNanos::default())
                .is_some()
        );

        r.reset();
        assert!(
            r.build_state(account_id(), UnixNanos::default(), UnixNanos::default())
                .is_none()
        );

        // After reset, user_stats alone must remain blocked because assets_seen was cleared.
        r.update_user_stats(&user_stats("40.0", "40.0", "0.0"));
        assert!(
            r.build_state(account_id(), UnixNanos::default(), UnixNanos::default())
                .is_none()
        );

        // After another reset, fresh USDC-only assets + user_stats must not retain pre-reset ETH.
        r.reset();
        r.update_assets(&asset_map(usdc_asset("10.0", "0.0", "40.0")));
        assert!(
            r.build_state(account_id(), UnixNanos::default(), UnixNanos::default())
                .is_none()
        );

        r.update_user_stats(&user_stats("40.0", "40.0", "0.0"));
        let state = r
            .build_state(account_id(), UnixNanos::default(), UnixNanos::default())
            .expect("ready after both post-reset streams")
            .expect("ok");
        assert_eq!(state.balances.len(), 1);
        assert_eq!(state.balances[0].currency.code.as_str(), "USDC");
    }
}
