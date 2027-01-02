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

use std::{collections::HashMap, num::NonZeroUsize, sync::Arc};

use anyhow::Context;
use nautilus_common::messages::data::DataResponse;
use nautilus_core::{DurationNanos, Params, UnixNanos, correctness::FAILED};
use nautilus_model::{
    data::{
        DataType, HasTsInit,
        bar::{Bar, BarType},
        custom::{CustomData, CustomDataTrait},
    },
    types::{Price, Quantity},
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::requests::RequestFailure;

/// Represents a Binance bar (kline/candlestick) with additional Binance-specific fields.
///
/// Extends the core `Bar` fields with `quote_volume`, `count`,
/// `taker_buy_base_volume`, and `taker_buy_quote_volume`.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.binance", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.binance")
)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BinanceBar {
    /// The bar type for this bar.
    pub bar_type: BarType,
    /// The bars open price.
    pub open: Price,
    /// The bars high price.
    pub high: Price,
    /// The bars low price.
    pub low: Price,
    /// The bars close price.
    pub close: Price,
    /// The bars volume.
    pub volume: Quantity,
    /// The quote asset volume.
    pub quote_volume: Decimal,
    /// The number of trades.
    pub count: u64,
    /// Taker buy base asset volume.
    pub taker_buy_base_volume: Decimal,
    /// Taker buy quote asset volume.
    pub taker_buy_quote_volume: Decimal,
    /// UNIX timestamp (nanoseconds) when the data event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the data object was initialized.
    pub ts_init: UnixNanos,
}

impl BinanceBar {
    /// Creates a new [`BinanceBar`] instance.
    #[expect(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        bar_type: BarType,
        open: Price,
        high: Price,
        low: Price,
        close: Price,
        volume: Quantity,
        quote_volume: Decimal,
        count: u64,
        taker_buy_base_volume: Decimal,
        taker_buy_quote_volume: Decimal,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> Self {
        Self {
            bar_type,
            open,
            high,
            low,
            close,
            volume,
            quote_volume,
            count,
            taker_buy_base_volume,
            taker_buy_quote_volume,
            ts_event,
            ts_init,
        }
    }

    /// Returns the metadata for the type, for use with serialization formats.
    #[must_use]
    pub fn get_metadata(bar_type: &BarType) -> HashMap<String, String> {
        let mut metadata = HashMap::new();
        metadata.insert("bar_type".to_string(), bar_type.to_string());
        metadata.insert(
            "instrument_id".to_string(),
            bar_type.instrument_id().to_string(),
        );
        metadata
    }

    /// Returns the taker sell base asset volume.
    #[must_use]
    pub fn taker_sell_base_volume(&self) -> Decimal {
        self.volume.as_decimal() - self.taker_buy_base_volume
    }

    /// Returns the taker sell quote asset volume.
    #[must_use]
    pub fn taker_sell_quote_volume(&self) -> Decimal {
        self.quote_volume - self.taker_buy_quote_volume
    }

    /// Returns the core bar representation.
    ///
    /// # Panics
    ///
    /// Panics if the low exceeds the high or if the open or close falls outside `[low, high]`.
    /// With debug assertions enabled, it also panics if the prices have different precisions.
    #[must_use]
    pub fn bar(&self) -> Bar {
        self.bar_checked().expect(FAILED)
    }

    pub(crate) fn bar_checked(&self) -> anyhow::Result<Bar> {
        Bar::new_checked(
            self.bar_type,
            self.open,
            self.high,
            self.low,
            self.close,
            self.volume,
            self.ts_event,
            self.ts_init,
        )
    }

    pub(crate) fn set_close_boundary(&mut self, close_tick: DurationNanos, now: UnixNanos) -> bool {
        match self.ts_event.checked_add(close_tick) {
            Some(boundary) if boundary <= now => {
                self.ts_init = boundary;
                true
            }
            _ => false,
        }
    }
}

impl HasTsInit for BinanceBar {
    fn ts_init(&self) -> UnixNanos {
        self.ts_init
    }
}

pub(crate) struct BinanceBarBatch<T> {
    pub(crate) bars: Vec<T>,
    pub(crate) error: Option<anyhow::Error>,
}

impl<T> BinanceBarBatch<T> {
    pub(crate) fn into_result(self) -> anyhow::Result<Vec<T>> {
        match self.error {
            Some(e) => Err(e),
            None => Ok(self.bars),
        }
    }

    pub(crate) fn into_response(
        self,
        response: impl FnOnce(Vec<T>) -> DataResponse,
    ) -> anyhow::Result<DataResponse> {
        match self.error {
            Some(e) if self.bars.is_empty() => Err(e),
            Some(e) => {
                let response = response(self.bars);
                Err(RequestFailure::with_response(e, response).into())
            }
            None => Ok(response(self.bars)),
        }
    }
}

impl BinanceBarBatch<BinanceBar> {
    pub(crate) fn project<T>(
        self,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        project: impl Fn(BinanceBar, Bar) -> T,
    ) -> BinanceBarBatch<T> {
        let mut bars = Vec::with_capacity(self.bars.len());

        for bar in self.bars {
            match bar.bar_checked() {
                Ok(core) => {
                    if start.is_none_or(|start| bar.ts_init >= start)
                        && end.is_none_or(|end| bar.ts_init <= end)
                    {
                        bars.push(project(bar, core));
                    }
                }
                Err(e) => {
                    return BinanceBarBatch {
                        bars,
                        error: Some(e),
                    };
                }
            }
        }

        BinanceBarBatch {
            bars,
            error: self.error,
        }
    }
}

pub(crate) fn binance_bar_data_type(bar_type: BarType) -> DataType {
    let metadata = Params::new(
        [
            (
                "bar_type".to_string(),
                serde_json::Value::String(bar_type.to_string()),
            ),
            (
                "instrument_id".to_string(),
                serde_json::Value::String(bar_type.instrument_id().to_string()),
            ),
        ]
        .into(),
    );
    DataType::new("BinanceBar", Some(metadata), Some(bar_type.to_string()))
}

pub(crate) fn binance_bars_to_custom_data(
    bar_type: BarType,
    batch: BinanceBarBatch<BinanceBar>,
    start: Option<UnixNanos>,
    end: Option<UnixNanos>,
) -> BinanceBarBatch<CustomData> {
    let data_type = binance_bar_data_type(bar_type);
    batch.project(start, end, |bar, _| {
        CustomData::new(Arc::new(bar), data_type.clone())
    })
}

pub(crate) fn parse_binance_bar_type(data_type: &DataType) -> anyhow::Result<BarType> {
    let raw = data_type
        .metadata()
        .as_ref()
        .and_then(|metadata| metadata.get("bar_type"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .context("BinanceBar custom data requires `bar_type` metadata")?;
    raw.parse()
        .with_context(|| format!("invalid bar_type metadata `{raw}`"))
}

pub(crate) fn validate_kline_limit(
    limit: Option<NonZeroUsize>,
    max: u32,
) -> anyhow::Result<Option<u32>> {
    let Some(limit) = limit.map(NonZeroUsize::get) else {
        return Ok(None);
    };

    anyhow::ensure!(
        limit <= max as usize,
        "Binance kline limit {limit} exceeds {max}"
    );
    Ok(Some(limit as u32))
}

impl CustomDataTrait for BinanceBar {
    fn type_name(&self) -> &'static str {
        "BinanceBar"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn ts_event(&self) -> UnixNanos {
        self.ts_event
    }

    fn to_json(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    fn clone_arc(&self) -> Arc<dyn CustomDataTrait> {
        Arc::new(self.clone())
    }

    fn eq_arc(&self, other: &dyn CustomDataTrait) -> bool {
        if let Some(o) = other.as_any().downcast_ref::<Self>() {
            self == o
        } else {
            false
        }
    }

    #[cfg(feature = "python")]
    fn to_pyobject(&self, py: pyo3::Python<'_>) -> pyo3::PyResult<pyo3::Py<pyo3::PyAny>> {
        nautilus_model::data::custom::clone_pyclass_to_pyobject(self, py)
    }

    fn type_name_static() -> &'static str {
        "BinanceBar"
    }

    fn from_json(value: serde_json::Value) -> anyhow::Result<Arc<dyn CustomDataTrait>> {
        // Price/Quantity deserialize from borrowed &str, so we must go through
        // a string representation rather than serde_json::from_value which
        // produces owned strings.
        let json_str = serde_json::to_string(&value)?;
        let parsed: Self = serde_json::from_str(&json_str)?;
        Ok(Arc::new(parsed))
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    fn stub_binance_bar() -> BinanceBar {
        binance_bar_with_volumes(Quantity::from("148976.11427815"), dec!(1756.87402397))
    }

    fn binance_bar_with_volumes(volume: Quantity, taker_buy_base_volume: Decimal) -> BinanceBar {
        BinanceBar::new(
            BarType::from("BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL"),
            Price::from("0.01634790"),
            Price::from("0.01640000"),
            Price::from("0.01575800"),
            Price::from("0.01577100"),
            volume,
            dec!(2434.19055334),
            100,
            taker_buy_base_volume,
            dec!(28.46694368),
            UnixNanos::from(1_650_000_000_000_000_000_u64),
            UnixNanos::from(1_650_000_000_000_000_000_u64),
        )
    }

    #[rstest]
    fn test_type_name() {
        let bar = stub_binance_bar();
        assert_eq!(bar.type_name(), "BinanceBar");
        assert_eq!(BinanceBar::type_name_static(), "BinanceBar");
    }

    #[rstest]
    fn test_taker_sell_base_volume() {
        let bar = binance_bar_with_volumes(Quantity::from("10.00"), dec!(3));
        assert_eq!(bar.taker_sell_base_volume(), dec!(7));
    }

    #[rstest]
    fn test_taker_sell_base_volume_fractional() {
        let bar = stub_binance_bar();
        assert_eq!(bar.taker_sell_base_volume(), dec!(147219.24025418));
    }

    #[rstest]
    #[case("10")]
    #[case("10.0")]
    #[case("10.00")]
    #[case("10.00000")]
    fn test_taker_sell_base_volume_matches_across_display_precisions(#[case] volume: &str) {
        let bar = binance_bar_with_volumes(Quantity::from(volume), dec!(3));
        assert_eq!(bar.taker_sell_base_volume(), dec!(7));
    }

    #[rstest]
    fn test_taker_sell_base_volume_zero_when_total_equals_taker_buy() {
        let bar = binance_bar_with_volumes(Quantity::from("10.00"), dec!(10));
        assert_eq!(bar.taker_sell_base_volume(), dec!(0));
    }

    #[rstest]
    fn test_taker_sell_quote_volume() {
        let bar = stub_binance_bar();
        assert_eq!(bar.taker_sell_quote_volume(), dec!(2405.72360966));
    }

    #[rstest]
    fn test_json_round_trip() {
        let bar = stub_binance_bar();
        let json = bar.to_json().unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let restored = BinanceBar::from_json(value).unwrap();
        let restored_bar = restored.as_any().downcast_ref::<BinanceBar>().unwrap();
        assert_eq!(restored_bar, &bar);
    }

    #[cfg(feature = "arrow")]
    #[rstest]
    fn test_binance_bar_catalog_round_trip() {
        use std::sync::Arc;

        use nautilus_model::data::{CustomData as CatalogCustomData, Data, DataType};
        use nautilus_persistence::backend::parquet::catalog::ParquetDataCatalog;
        use nautilus_serialization::ensure_custom_data_registered;
        use tempfile::TempDir;

        ensure_custom_data_registered::<BinanceBar>();
        let temp_dir = TempDir::new().unwrap();
        let catalog = ParquetDataCatalog::builder()
            .uri(temp_dir.path())
            .build()
            .unwrap();
        let mut catalog = catalog;
        let bar = stub_binance_bar();
        let bar_type_str = bar.bar_type.to_string();
        let data_type = DataType::new("BinanceBar", None, Some(bar_type_str.clone()));

        let path = catalog
            .write_custom_data_batch(
                vec![CatalogCustomData::new(Arc::new(bar.clone()), data_type)],
                None,
                None,
                Some(false),
            )
            .unwrap();
        assert!(
            path.to_string_lossy()
                .contains("data/custom/BinanceBar/BTCUSDT.BINANCE-1-MINUTE-LAST-EXTERNAL")
        );

        let rows = catalog
            .query_custom_data_dynamic(
                "BinanceBar",
                Some(&[bar_type_str]),
                None,
                None,
                None,
                None,
                true,
            )
            .unwrap();
        assert_eq!(rows.len(), 1);

        match &rows[0] {
            Data::Custom(custom) => {
                let row = custom
                    .data
                    .as_any()
                    .downcast_ref::<BinanceBar>()
                    .expect("expected BinanceBar");
                assert_eq!(row, &bar);
            }
            other => panic!("Expected Data::Custom, was {other:?}"),
        }
    }
}
