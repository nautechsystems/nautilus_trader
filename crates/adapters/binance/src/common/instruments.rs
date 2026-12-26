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

//! Binance instrument selection and request completion.

use std::{
    future::Future,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ahash::AHashSet;
use anyhow::Context;
use nautilus_common::{
    config::ConfigError,
    live::sender::EventSender,
    messages::{
        DataEvent,
        data::{DataRequestFailed, DataResponse},
    },
};
use nautilus_core::UUID4;
use nautilus_live::task::TaskGroup;
use nautilus_model::identifiers::InstrumentId;

use crate::{common::enums::BinanceProductType, config::BinanceInstrumentProviderConfig};

pub(crate) const CONTRACT_TYPE_INFO_KEY: &str = "contract_type";

/// Normalized Binance instrument selector.
#[derive(Clone, Debug)]
pub struct BinanceInstrumentSelector {
    load_all: bool,
    load_ids: AHashSet<InstrumentId>,
    symbols: Option<AHashSet<String>>,
    bases: Option<AHashSet<String>>,
    quotes: Option<AHashSet<String>>,
    contract_types: Option<AHashSet<String>>,
}

impl BinanceInstrumentSelector {
    /// Creates a selector from provider configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if instrument loading configuration is invalid.
    pub fn new(
        config: &BinanceInstrumentProviderConfig,
        product_type: BinanceProductType,
    ) -> anyhow::Result<Self> {
        config.validate(product_type)?;

        let load_ids = config
            .load_ids
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|value| InstrumentId::from_str(value))
            .collect::<Result<AHashSet<_>, _>>()?;

        Ok(Self {
            load_all: config.load_all,
            load_ids,
            symbols: filter_values(config, "symbols")?,
            bases: filter_values(config, "bases")?,
            quotes: filter_values(config, "quotes")?,
            contract_types: filter_values(config, "contract_types")?,
        })
    }

    /// Returns whether the symbol was explicitly selected via `load_ids` or the `symbols` filter.
    ///
    /// Broad category filters (`bases`, `quotes`, `contract_types`) do not count:
    /// they still match bulk loads where non-trading skips are routine.
    #[must_use]
    pub fn is_explicit(&self, instrument_id: InstrumentId, symbol: &str) -> bool {
        self.load_ids.contains(&instrument_id)
            || self
                .symbols
                .as_ref()
                .is_some_and(|values| contains(values, symbol))
    }

    /// Returns whether the definition passes startup selection and venue filters.
    #[must_use]
    pub fn includes(
        &self,
        instrument_id: InstrumentId,
        symbol: &str,
        base: &str,
        quote: &str,
        contract_type: Option<&str>,
    ) -> bool {
        if !self.load_all && !self.load_ids.contains(&instrument_id) {
            return false;
        }

        self.includes_venue_filters(symbol, base, quote, contract_type)
    }

    pub(crate) fn validate_venue_filters(
        &self,
        instrument_id: InstrumentId,
        symbol: &str,
        base: &str,
        quote: &str,
        contract_type: Option<&str>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.includes_venue_filters(symbol, base, quote, contract_type),
            "Binance instrument {instrument_id} is excluded by the configured venue filters"
        );
        Ok(())
    }

    fn includes_venue_filters(
        &self,
        symbol: &str,
        base: &str,
        quote: &str,
        contract_type: Option<&str>,
    ) -> bool {
        matches_filter(&self.symbols, symbol)
            && matches_filter(&self.bases, base)
            && matches_filter(&self.quotes, quote)
            && self
                .contract_types
                .as_ref()
                .is_none_or(|values| contract_type.is_some_and(|value| contains(values, value)))
    }
}

pub(crate) fn find_instrument_symbol<T>(
    symbols: Vec<T>,
    instrument_id: InstrumentId,
    raw_symbol: &str,
    symbol: impl Fn(&T) -> &str,
) -> anyhow::Result<T> {
    let mut matching = symbols
        .into_iter()
        .filter(|item| symbol(item) == raw_symbol);
    let instrument = matching
        .next()
        .with_context(|| format!("Binance instrument {instrument_id} not found"))?;
    anyhow::ensure!(
        matching.next().is_none(),
        "Duplicate Binance instrument {instrument_id}"
    );
    Ok(instrument)
}

pub(crate) fn spawn_instrument_request<T: Send + 'static>(
    command_tasks: &TaskGroup,
    sender: EventSender<DataEvent>,
    request_id: UUID4,
    update_lock: Arc<tokio::sync::Mutex<()>>,
    publish_lock: Arc<parking_lot::Mutex<()>>,
    fetch: impl Future<Output = anyhow::Result<T>> + Send + 'static,
    respond: impl FnOnce(T) -> DataResponse + Send + 'static,
) -> anyhow::Result<()> {
    let tasks = command_tasks.spawner()?;
    let cancel = tasks.cancellation_token();

    let completion = Arc::new(InstrumentRequestCompletion {
        sender,
        request_id,
        pending: AtomicBool::new(true),
    });

    let task_completion = Arc::clone(&completion);

    let admission = tasks.spawn(async move {
        let update_guard = cancel.run_until_cancelled(update_lock.lock()).await;
        let fetched = if update_guard.is_some() {
            cancel.run_until_cancelled(fetch).await
        } else {
            None
        };

        let _publish_guard = publish_lock.lock();

        let result = match fetched {
            Some(result) if !cancel.is_cancelled() => result.map(respond),
            _ => Err(InstrumentRequestCompletion::cancelled()),
        };

        task_completion.complete(result);
    });

    // Keep the completion alive until admission decides whether the task owes a response
    if admission.is_err() {
        completion.pending.store(false, Ordering::Relaxed);
    }

    admission?;
    Ok(())
}

struct InstrumentRequestCompletion {
    sender: EventSender<DataEvent>,
    request_id: UUID4,
    pending: AtomicBool,
}

impl InstrumentRequestCompletion {
    fn complete(&self, result: anyhow::Result<DataResponse>) {
        if !self.pending.swap(false, Ordering::Relaxed) {
            return;
        }

        let event = match result {
            Ok(response) => DataEvent::Response(response),
            Err(e) => DataEvent::RequestFailed(DataRequestFailed {
                request_id: self.request_id,
                reason: format!("{e:#}"),
                response: None,
            }),
        };

        if let Err(e) = self.sender.send(event) {
            log::error!(
                "Failed to complete Binance instrument request {}: {e}",
                self.request_id
            );
        }
    }

    fn cancelled() -> anyhow::Error {
        anyhow::anyhow!("Binance instrument request cancelled")
    }
}

impl Drop for InstrumentRequestCompletion {
    fn drop(&mut self) {
        if *self.pending.get_mut() {
            self.complete(Err(Self::cancelled()));
        }
    }
}

pub(crate) fn filter_values(
    config: &BinanceInstrumentProviderConfig,
    key: &str,
) -> anyhow::Result<Option<AHashSet<String>>> {
    let Some(value) = config.filters.get(key) else {
        return Ok(None);
    };

    let values = match value {
        serde_json::Value::String(value) => vec![value.as_str()],
        serde_json::Value::Array(values) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("filter {key:?} contains a non-string value"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?,
        _ => anyhow::bail!("filter {key:?} is not a string or array"),
    };

    let mut normalized = AHashSet::with_capacity(values.len());
    for value in values {
        if !normalized.insert(value.trim().to_ascii_uppercase()) {
            anyhow::bail!(ConfigError::duplicate(
                format!("instrument_provider.filters.{key}"),
                None
            ));
        }
    }

    Ok(Some(normalized))
}

fn matches_filter(values: &Option<AHashSet<String>>, value: &str) -> bool {
    values.as_ref().is_none_or(|values| contains(values, value))
}

fn contains(values: &AHashSet<String>, value: &str) -> bool {
    values.contains(&value.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use nautilus_model::identifiers::InstrumentId;
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_find_instrument_symbol_rejects_duplicates() {
        let id = InstrumentId::from("BTCUSDT.BINANCE");
        let error =
            find_instrument_symbol(vec!["BTCUSDT", "BTCUSDT"], id, "BTCUSDT", |s| s).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Duplicate Binance instrument BTCUSDT.BINANCE"
        );
    }

    #[rstest]
    #[case::cancelled(false, "Binance instrument request cancelled")]
    #[case::completed(true, "definition unavailable")]
    fn test_dropped_instrument_request_completion(
        #[case] completed: bool,
        #[case] expected_reason: &str,
    ) {
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let request_id = UUID4::new();

        let completion = InstrumentRequestCompletion {
            sender: sender.into(),
            request_id,
            pending: AtomicBool::new(true),
        };

        if completed {
            completion.complete(Err(anyhow::anyhow!("definition unavailable")));
        }

        drop(completion);

        let DataEvent::RequestFailed(failure) = events.try_recv().unwrap() else {
            panic!("expected a terminal instrument request failure");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, expected_reason);
        assert!(failure.response.is_none());
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[rstest]
    fn test_selector_load_ids_and_filters_are_both_discriminating() {
        let config = BinanceInstrumentProviderConfig {
            load_all: false,
            load_ids: Some(vec!["ETHUSDT-PERP.BINANCE".to_string()]),
            filters: HashMap::from([
                ("bases".to_string(), serde_json::json!(["eth"])),
                ("quotes".to_string(), serde_json::json!("usdt")),
                (
                    "contract_types".to_string(),
                    serde_json::json!(["PERPETUAL"]),
                ),
            ]),
            ..Default::default()
        };

        let selector = BinanceInstrumentSelector::new(&config, BinanceProductType::UsdM).unwrap();

        assert!(selector.includes(
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            "ETHUSDT",
            "ETH",
            "USDT",
            Some("PERPETUAL"),
        ));
        assert!(!selector.includes(
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            "BTCUSDT",
            "BTC",
            "USDT",
            Some("PERPETUAL"),
        ));
        assert!(!selector.includes(
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            "ETHUSDT",
            "ETH",
            "USDT",
            Some("CURRENT_QUARTER"),
        ));
    }

    #[rstest]
    fn test_selector_load_all_still_applies_venue_filters() {
        let config = BinanceInstrumentProviderConfig {
            filters: HashMap::from([("symbols".to_string(), serde_json::json!(["btcusdt"]))]),
            ..Default::default()
        };

        let selector = BinanceInstrumentSelector::new(&config, BinanceProductType::Spot).unwrap();

        assert!(selector.includes(
            InstrumentId::from("BTCUSDT.BINANCE"),
            "BTCUSDT",
            "BTC",
            "USDT",
            None,
        ));
        assert!(!selector.includes(
            InstrumentId::from("ETHUSDT.BINANCE"),
            "ETHUSDT",
            "ETH",
            "USDT",
            None,
        ));
    }

    #[rstest]
    fn test_is_explicit_matches_load_ids_and_symbol_filters_only() {
        let config = BinanceInstrumentProviderConfig {
            load_all: false,
            load_ids: Some(vec!["BTCUSDT.BINANCE".to_string()]),
            filters: HashMap::from([
                ("symbols".to_string(), serde_json::json!(["ethusdt"])),
                ("quotes".to_string(), serde_json::json!("USDT")),
            ]),
            ..Default::default()
        };

        let selector = BinanceInstrumentSelector::new(&config, BinanceProductType::Spot).unwrap();

        assert!(selector.is_explicit(InstrumentId::from("BTCUSDT.BINANCE"), "BTCUSDT"));
        assert!(selector.is_explicit(InstrumentId::from("ETHUSDT.BINANCE"), "ETHUSDT"));
        assert!(!selector.is_explicit(InstrumentId::from("SOLUSDT.BINANCE"), "SOLUSDT"));
    }

    #[rstest]
    fn test_is_explicit_is_false_for_bulk_loads() {
        let selector = BinanceInstrumentSelector::new(
            &BinanceInstrumentProviderConfig::default(),
            BinanceProductType::Spot,
        )
        .unwrap();

        assert!(!selector.is_explicit(InstrumentId::from("BTCUSDT.BINANCE"), "BTCUSDT"));
    }

    #[rstest]
    fn test_constructor_rejects_duplicate_ids() {
        let config = BinanceInstrumentProviderConfig {
            load_ids: Some(vec![
                "BTCUSDT.BINANCE".to_string(),
                "BTCUSDT.BINANCE".to_string(),
            ]),
            ..Default::default()
        };

        let error = BinanceInstrumentSelector::new(&config, BinanceProductType::Spot).unwrap_err();

        assert_eq!(
            error.downcast_ref::<ConfigError>(),
            Some(&ConfigError::duplicate(
                "instrument_provider.load_ids",
                None
            )),
        );
    }

    #[rstest]
    fn test_constructor_rejects_spot_contract_filter() {
        let config = BinanceInstrumentProviderConfig {
            filters: HashMap::from([(
                "contract_types".to_string(),
                serde_json::json!(["PERPETUAL"]),
            )]),
            ..Default::default()
        };

        let error = BinanceInstrumentSelector::new(&config, BinanceProductType::Spot).unwrap_err();

        assert_eq!(
            error.to_string(),
            "unsupported Binance instrument filter \"contract_types\" for Spot"
        );
    }
}
