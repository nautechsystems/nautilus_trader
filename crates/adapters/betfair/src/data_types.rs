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

//! Betfair-specific custom data types.
//!
//! These types carry Betfair domain data through the Nautilus data engine as
//! [`CustomData`](nautilus_model::data::CustomData). Each type uses the
//! `#[custom_data(pyo3)]` and `#[arrow_custom_data(pyo3)]` macros, which generate the model and
//! Arrow persistence implementations respectively. The Arrow implementations require the `arrow`
//! feature.
//!
//! Call [`register_betfair_custom_data`] once (e.g. during client `connect()`)
//! to register all types for JSON encoding, and Arrow encoding when the `arrow` feature is enabled.
//!
//! Absent optional race telemetry values use `f64::NAN` as the sentinel.

use nautilus_core::UnixNanos;
use nautilus_model::{
    custom_data,
    enums::{BookAction, OrderSide},
    identifiers::InstrumentId,
};
#[cfg(feature = "arrow")]
use nautilus_serialization::arrow_custom_data;
use rust_decimal::Decimal;

/// Serde adapter for f64 fields that use NaN as a sentinel for absent values.
/// Serializes NaN as JSON `null` and deserializes `null` back to NaN,
/// avoiding `serde_json` errors on non-finite floats.
mod nan_as_null {
    pub(super) fn serialize<S: serde::Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
        if v.is_nan() {
            s.serialize_none()
        } else {
            s.serialize_f64(*v)
        }
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        use serde::Deserialize;
        Ok(Option::<f64>::deserialize(d)?.unwrap_or(f64::NAN))
    }
}

/// Betfair ticker data from MCM runner changes.
///
/// Carries last traded price, traded volume, and starting price
/// near/far values per runner.
#[cfg_attr(feature = "arrow", arrow_custom_data(pyo3))]
#[custom_data(pyo3)]
pub struct BetfairTicker {
    /// The instrument ID for this ticker.
    pub instrument_id: InstrumentId,
    /// Last traded price.
    pub last_traded_price: Option<Decimal>,
    /// Total traded volume.
    pub traded_volume: Option<Decimal>,
    /// Starting price near (projected BSP from matched portion).
    pub starting_price_near: Option<Decimal>,
    /// Starting price far (projected BSP from unmatched portion).
    pub starting_price_far: Option<Decimal>,
    /// UNIX timestamp (nanoseconds) when the data event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the instance was initialized.
    pub ts_init: UnixNanos,
}

/// Realized Betfair Starting Price (BSP) for a runner.
///
/// Emitted from the market definition when a runner's BSP is determined.
#[cfg_attr(feature = "arrow", arrow_custom_data(pyo3))]
#[custom_data(pyo3)]
pub struct BetfairStartingPrice {
    /// The instrument ID for this starting price.
    pub instrument_id: InstrumentId,
    /// The realized best starting price value.
    pub bsp: Decimal,
    /// UNIX timestamp (nanoseconds) when the data event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the instance was initialized.
    pub ts_init: UnixNanos,
}

/// BSP order book delta from starting price back/lay arrays.
///
/// Mirrors `OrderBookDelta` fields as a custom data type so strategies
/// can subscribe specifically to BSP book updates (spb/spl) separately
/// from the exchange order book (atb/atl).
#[cfg_attr(feature = "arrow", arrow_custom_data(pyo3))]
#[custom_data(pyo3)]
pub struct BetfairBspBookDelta {
    /// The instrument ID for this BSP delta.
    pub instrument_id: InstrumentId,
    /// The book action (add/update/delete/clear).
    #[custom_data_field(native_enum)]
    pub action: BookAction,
    /// The order side.
    #[custom_data_field(native_enum)]
    pub side: OrderSide,
    /// The price level.
    pub price: Decimal,
    /// The size at this price level.
    pub size: Decimal,
    /// UNIX timestamp (nanoseconds) when the data event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the instance was initialized.
    pub ts_init: UnixNanos,
}

/// Marker emitted after all changes in an MCM sequence are processed.
///
/// Strategies can use this to know when a coherent set of market updates
/// has been fully delivered.
#[cfg_attr(feature = "arrow", arrow_custom_data(pyo3))]
#[custom_data(pyo3)]
pub struct BetfairSequenceCompleted {
    /// UNIX timestamp (nanoseconds) when the data event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the instance was initialized.
    pub ts_init: UnixNanos,
}

/// Betfair order void event (e.g. VAR void).
///
/// Published when a matched bet is retroactively voided by Betfair, such as
/// when a goal is disallowed following a VAR review.
#[cfg_attr(feature = "arrow", arrow_custom_data(pyo3))]
#[custom_data(pyo3)]
pub struct BetfairOrderVoided {
    /// The instrument ID for the voided order.
    pub instrument_id: InstrumentId,
    /// The client order ID.
    pub client_order_id: String,
    /// The venue (Betfair) order ID (bet ID).
    pub venue_order_id: String,
    /// The size that was voided.
    pub size_voided: Decimal,
    /// The order price.
    pub price: Decimal,
    /// The original order size.
    pub size: Decimal,
    /// The order side ("BACK" or "LAY").
    pub side: String,
    /// The average price matched.
    pub avg_price_matched: Option<Decimal>,
    /// The total size matched.
    pub size_matched: Option<Decimal>,
    /// The void reason. Empty string if absent.
    pub reason: String,
    /// UNIX timestamp (nanoseconds) when the data event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the instance was initialized.
    pub ts_init: UnixNanos,
}

/// GPS tracking data for a single runner from RCM (Race Change Messages).
///
/// Betfair's Total Performance Data (TPD) provides real-time GPS positions,
/// speed, and stride frequency for each runner in supported races.
#[cfg_attr(feature = "arrow", arrow_custom_data(pyo3))]
#[custom_data(pyo3)]
pub struct BetfairRaceRunnerData {
    /// Race identifier (e.g. "28587288.1650").
    pub race_id: String,
    /// Betfair market identifier.
    pub market_id: String,
    /// Betfair selection identifier.
    pub selection_id: i64,
    /// GPS latitude coordinate. `f64::NAN` if absent.
    #[serde(
        serialize_with = "nan_as_null::serialize",
        deserialize_with = "nan_as_null::deserialize"
    )]
    pub latitude: f64,
    /// GPS longitude coordinate. `f64::NAN` if absent.
    #[serde(
        serialize_with = "nan_as_null::serialize",
        deserialize_with = "nan_as_null::deserialize"
    )]
    pub longitude: f64,
    /// Speed in m/s (Doppler-derived). `f64::NAN` if absent.
    #[serde(
        serialize_with = "nan_as_null::serialize",
        deserialize_with = "nan_as_null::deserialize"
    )]
    pub speed: f64,
    /// Distance to finish in meters. `f64::NAN` if absent.
    #[serde(
        serialize_with = "nan_as_null::serialize",
        deserialize_with = "nan_as_null::deserialize"
    )]
    pub progress: f64,
    /// Stride frequency in Hz. `f64::NAN` if absent.
    #[serde(
        serialize_with = "nan_as_null::serialize",
        deserialize_with = "nan_as_null::deserialize"
    )]
    pub stride_frequency: f64,
    /// UNIX timestamp (nanoseconds) when the data event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the instance was initialized.
    pub ts_init: UnixNanos,
}

/// Race-level progress from RCM (Race Change Messages).
///
/// Provides sectional timing, race order, and obstacle data for the
/// overall race rather than individual runners.
#[cfg_attr(feature = "arrow", arrow_custom_data(pyo3))]
#[custom_data(pyo3)]
pub struct BetfairRaceProgress {
    /// Race identifier (e.g. "28587288.1650").
    pub race_id: String,
    /// Betfair market identifier.
    pub market_id: String,
    /// Gate/sectional name (e.g. "1f", "2f", "Finish"). Empty if absent.
    pub gate_name: String,
    /// Sectional time in seconds. `f64::NAN` if absent.
    #[serde(
        serialize_with = "nan_as_null::serialize",
        deserialize_with = "nan_as_null::deserialize"
    )]
    pub sectional_time: f64,
    /// Running time since race start in seconds. `f64::NAN` if absent.
    #[serde(
        serialize_with = "nan_as_null::serialize",
        deserialize_with = "nan_as_null::deserialize"
    )]
    pub running_time: f64,
    /// Speed of lead horse in m/s. `f64::NAN` if absent.
    #[serde(
        serialize_with = "nan_as_null::serialize",
        deserialize_with = "nan_as_null::deserialize"
    )]
    pub speed: f64,
    /// Distance to finish for leading horse in meters. `f64::NAN` if absent.
    #[serde(
        serialize_with = "nan_as_null::serialize",
        deserialize_with = "nan_as_null::deserialize"
    )]
    pub progress: f64,
    /// Runner order by selection ID (JSON-encoded array). Empty if absent.
    pub order: String,
    /// Jump obstacles (JSON-encoded array of {"J":int,"L":float}). Empty if absent.
    pub jumps: String,
    /// UNIX timestamp (nanoseconds) when the data event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the instance was initialized.
    pub ts_init: UnixNanos,
}

#[cfg_attr(feature = "arrow", arrow_custom_data(pyo3))]
#[custom_data(pyo3)]
pub struct BetfairCricketMatch {
    /// Betfair event identifier.
    pub event_id: String,
    /// Betfair market identifier.
    pub market_id: String,
    /// Fixture metadata (JSON-encoded object). Empty if absent.
    pub fixture_info: String,
    /// Home team metadata (JSON-encoded object). Empty if absent.
    pub home_team: String,
    /// Away team metadata (JSON-encoded object). Empty if absent.
    pub away_team: String,
    /// Match statistics (JSON-encoded object). Empty if absent.
    pub match_stats: String,
    /// Match incidents (JSON-encoded object). Empty if absent.
    pub incident_list_wrapper: String,
    /// UNIX timestamp (nanoseconds) when the data event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the instance was initialized.
    pub ts_init: UnixNanos,
}

/// Registers all Betfair custom data types for JSON encoding, and Arrow encoding when the
/// `arrow` feature is enabled.
///
/// This must be called once before emitting or persisting Betfair custom data.
/// Safe to call multiple times (idempotent via internal `Once` guards).
pub fn register_betfair_custom_data() {
    #[cfg(feature = "arrow")]
    {
        nautilus_serialization::ensure_custom_data_registered::<BetfairTicker>();
        nautilus_serialization::ensure_custom_data_registered::<BetfairStartingPrice>();
        nautilus_serialization::ensure_custom_data_registered::<BetfairBspBookDelta>();
        nautilus_serialization::ensure_custom_data_registered::<BetfairSequenceCompleted>();
        nautilus_serialization::ensure_custom_data_registered::<BetfairOrderVoided>();
        nautilus_serialization::ensure_custom_data_registered::<BetfairRaceRunnerData>();
        nautilus_serialization::ensure_custom_data_registered::<BetfairRaceProgress>();
        nautilus_serialization::ensure_custom_data_registered::<BetfairCricketMatch>();
    }

    #[cfg(not(feature = "arrow"))]
    {
        let _ = nautilus_model::data::ensure_custom_data_json_registered::<BetfairTicker>();
        let _ = nautilus_model::data::ensure_custom_data_json_registered::<BetfairStartingPrice>();
        let _ = nautilus_model::data::ensure_custom_data_json_registered::<BetfairBspBookDelta>();
        let _ =
            nautilus_model::data::ensure_custom_data_json_registered::<BetfairSequenceCompleted>();
        let _ = nautilus_model::data::ensure_custom_data_json_registered::<BetfairOrderVoided>();
        let _ = nautilus_model::data::ensure_custom_data_json_registered::<BetfairRaceRunnerData>();
        let _ = nautilus_model::data::ensure_custom_data_json_registered::<BetfairRaceProgress>();
        let _ = nautilus_model::data::ensure_custom_data_json_registered::<BetfairCricketMatch>();
    }
}

#[cfg(test)]
mod tests {
    use nautilus_model::data::{CustomDataTrait, register_custom_data_json};
    #[cfg(feature = "arrow")]
    use nautilus_serialization::arrow::ArrowSchemaProvider;
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::*;

    #[cfg(feature = "arrow")]
    #[rstest]
    fn test_betfair_ticker_schema() {
        let schema = BetfairTicker::get_schema(None);
        let field_names: Vec<_> = schema.fields().iter().map(|f| f.name().clone()).collect();
        assert!(field_names.iter().any(|i: &String| i == "instrument_id"));
        assert!(
            field_names
                .iter()
                .any(|i: &String| i == "last_traded_price")
        );
        assert!(field_names.iter().any(|i: &String| i == "traded_volume"));
        assert!(
            field_names
                .iter()
                .any(|i: &String| i == "starting_price_near")
        );
        assert!(
            field_names
                .iter()
                .any(|i: &String| i == "starting_price_far")
        );
        assert!(field_names.iter().any(|i: &String| i == "ts_event"));
        assert!(field_names.iter().any(|i: &String| i == "ts_init"));
    }

    #[cfg(feature = "arrow")]
    #[rstest]
    fn test_betfair_starting_price_schema() {
        let schema = BetfairStartingPrice::get_schema(None);
        let field_names: Vec<_> = schema.fields().iter().map(|f| f.name().clone()).collect();
        assert!(field_names.iter().any(|i: &String| i == "instrument_id"));
        assert!(field_names.iter().any(|i: &String| i == "bsp"));
        assert!(field_names.iter().any(|i: &String| i == "ts_event"));
        assert!(field_names.iter().any(|i: &String| i == "ts_init"));
    }

    #[cfg(feature = "arrow")]
    #[rstest]
    fn test_betfair_bsp_book_delta_schema() {
        let schema = BetfairBspBookDelta::get_schema(None);
        let field_names: Vec<_> = schema.fields().iter().map(|f| f.name().clone()).collect();
        assert!(field_names.iter().any(|i: &String| i == "instrument_id"));
        assert!(field_names.iter().any(|i: &String| i == "action"));
        assert!(field_names.iter().any(|i: &String| i == "side"));
        assert!(field_names.iter().any(|i: &String| i == "price"));
        assert!(field_names.iter().any(|i: &String| i == "size"));
        assert!(field_names.iter().any(|i: &String| i == "ts_event"));
        assert!(field_names.iter().any(|i: &String| i == "ts_init"));
        assert_eq!(
            schema.field_with_name("action").unwrap().data_type(),
            &nautilus_serialization::arrow::enum_dictionary_data_type(),
        );
        assert_eq!(
            schema.field_with_name("side").unwrap().data_type(),
            &nautilus_serialization::arrow::enum_dictionary_data_type(),
        );
    }

    #[cfg(feature = "arrow")]
    #[rstest]
    fn test_betfair_sequence_completed_schema() {
        let schema = BetfairSequenceCompleted::get_schema(None);
        let field_names: Vec<_> = schema.fields().iter().map(|f| f.name().clone()).collect();
        assert!(field_names.iter().any(|i: &String| i == "ts_event"));
        assert!(field_names.iter().any(|i: &String| i == "ts_init"));
    }

    #[cfg(feature = "arrow")]
    #[rstest]
    fn test_betfair_order_voided_schema() {
        let schema = BetfairOrderVoided::get_schema(None);
        let field_names: Vec<_> = schema.fields().iter().map(|f| f.name().clone()).collect();
        assert!(field_names.iter().any(|i: &String| i == "instrument_id"));
        assert!(field_names.iter().any(|i: &String| i == "client_order_id"));
        assert!(field_names.iter().any(|i: &String| i == "venue_order_id"));
        assert!(field_names.iter().any(|i: &String| i == "size_voided"));
        assert!(field_names.iter().any(|i: &String| i == "reason"));
    }

    #[rstest]
    fn test_register_betfair_custom_data_is_idempotent() {
        register_betfair_custom_data();
        register_betfair_custom_data();
    }

    #[rstest]
    fn test_register_betfair_custom_data_registers_json_deserializers() {
        register_betfair_custom_data();

        assert_json_registered::<BetfairTicker>();
        assert_json_registered::<BetfairStartingPrice>();
        assert_json_registered::<BetfairBspBookDelta>();
        assert_json_registered::<BetfairSequenceCompleted>();
        assert_json_registered::<BetfairOrderVoided>();
        assert_json_registered::<BetfairRaceRunnerData>();
        assert_json_registered::<BetfairRaceProgress>();
        assert_json_registered::<BetfairCricketMatch>();
    }

    fn assert_json_registered<T: CustomDataTrait>() {
        let type_name = T::type_name_static();
        let err = register_custom_data_json::<T>().unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("Custom data type \"{type_name}\" is already registered for JSON"),
        );
    }

    #[cfg(feature = "arrow")]
    #[rstest]
    fn test_betfair_race_runner_data_schema() {
        let schema = BetfairRaceRunnerData::get_schema(None);
        let field_names: Vec<_> = schema.fields().iter().map(|f| f.name().clone()).collect();
        assert!(field_names.iter().any(|i: &String| i == "race_id"));
        assert!(field_names.iter().any(|i: &String| i == "market_id"));
        assert!(field_names.iter().any(|i: &String| i == "selection_id"));
        assert!(field_names.iter().any(|i: &String| i == "latitude"));
        assert!(field_names.iter().any(|i: &String| i == "longitude"));
        assert!(field_names.iter().any(|i: &String| i == "speed"));
        assert!(field_names.iter().any(|i: &String| i == "progress"));
        assert!(field_names.iter().any(|i: &String| i == "stride_frequency"));
    }

    #[cfg(feature = "arrow")]
    #[rstest]
    fn test_betfair_race_progress_schema() {
        let schema = BetfairRaceProgress::get_schema(None);
        let field_names: Vec<_> = schema.fields().iter().map(|f| f.name().clone()).collect();
        assert!(field_names.iter().any(|i: &String| i == "race_id"));
        assert!(field_names.iter().any(|i: &String| i == "market_id"));
        assert!(field_names.iter().any(|i: &String| i == "gate_name"));
        assert!(field_names.iter().any(|i: &String| i == "sectional_time"));
        assert!(field_names.iter().any(|i: &String| i == "running_time"));
        assert!(field_names.iter().any(|i: &String| i == "speed"));
        assert!(field_names.iter().any(|i: &String| i == "progress"));
        assert!(field_names.iter().any(|i: &String| i == "order"));
        assert!(field_names.iter().any(|i: &String| i == "jumps"));
    }

    #[cfg(feature = "arrow")]
    #[rstest]
    fn test_betfair_cricket_match_schema() {
        let schema = BetfairCricketMatch::get_schema(None);
        let field_names: Vec<_> = schema.fields().iter().map(|f| f.name().clone()).collect();
        assert!(field_names.iter().any(|i: &String| i == "event_id"));
        assert!(field_names.iter().any(|i: &String| i == "market_id"));
        assert!(field_names.iter().any(|i: &String| i == "match_stats"));
        assert!(
            field_names
                .iter()
                .any(|i: &String| i == "incident_list_wrapper")
        );
    }

    #[rstest]
    fn test_race_runner_data_nan_json_roundtrip() {
        let data = BetfairRaceRunnerData::new(
            "28587288.1650".to_string(),
            "1.1234567".to_string(),
            7_390_417,
            51.4189543,
            -0.4058491,
            17.8,
            f64::NAN,
            f64::NAN,
            UnixNanos::from(1_000_000_000_u64),
            UnixNanos::from(1_000_000_000_u64),
        );

        let json = serde_json::to_string(&data).unwrap();
        assert!(json.contains("\"progress\":null"));
        assert!(json.contains("\"stride_frequency\":null"));
        assert!(json.contains("\"latitude\":51.4189543"));

        let parsed: BetfairRaceRunnerData = serde_json::from_str(&json).unwrap();
        assert!(parsed.progress.is_nan());
        assert!(parsed.stride_frequency.is_nan());
        assert_eq!(parsed.latitude, 51.4189543);
        assert_eq!(parsed.selection_id, 7_390_417);
    }

    #[rstest]
    fn test_betfair_ticker_optional_decimal_json_roundtrip() {
        let ticker = BetfairTicker::new(
            InstrumentId::from("1.234-56789-0.0.BETFAIR"),
            Some(Decimal::new(15, 1)),
            Some(Decimal::new(100, 0)),
            None,
            None,
            UnixNanos::from(1_000_000_000_u64),
            UnixNanos::from(1_000_000_000_u64),
        );

        let json = serde_json::to_string(&ticker).unwrap();
        assert!(json.contains("\"starting_price_near\":null"));
        assert!(json.contains("\"starting_price_far\":null"));

        let parsed: BetfairTicker = serde_json::from_str(&json).unwrap();
        assert!(parsed.starting_price_near.is_none());
        assert!(parsed.starting_price_far.is_none());
        assert_eq!(parsed.last_traded_price, Some(Decimal::new(15, 1)));
        assert_eq!(parsed.traded_volume, Some(Decimal::new(100, 0)));
    }

    #[cfg(feature = "arrow")]
    #[rstest]
    fn test_betfair_ticker_optional_decimal_arrow_roundtrip() {
        use arrow::{array::Array, datatypes::DataType};
        use nautilus_model::data::Data;
        use nautilus_serialization::arrow::{DecodeDataFromRecordBatch, EncodeToRecordBatch};

        let original = BetfairTicker::new(
            InstrumentId::from("1.234-56789-0.0.BETFAIR"),
            Some(Decimal::new(15, 1)),
            Some(Decimal::new(123_456_789_012_345_678, 16)),
            None,
            Some(Decimal::new(425, 2)),
            UnixNanos::from(1_000_000_000),
            UnixNanos::from(1_000_000_001),
        );
        let metadata = original.metadata();
        let batch =
            BetfairTicker::encode_batch(&metadata, std::slice::from_ref(&original)).unwrap();
        let schema = batch.schema();

        assert_eq!(
            schema
                .field_with_name("last_traded_price")
                .unwrap()
                .data_type(),
            &DataType::Decimal128(38, 16),
        );
        assert!(
            batch
                .column_by_name("starting_price_near")
                .unwrap()
                .is_null(0)
        );

        let decoded = BetfairTicker::decode_data_batch(&schema.metadata().into(), batch).unwrap();

        let Data::Custom(custom) = &decoded[0] else {
            panic!("expected custom data");
        };
        let decoded = custom
            .data
            .as_any()
            .downcast_ref::<BetfairTicker>()
            .unwrap();

        assert_eq!(decoded, &original);
    }

    #[rstest]
    fn test_betfair_starting_price_decimal_json_roundtrip() {
        let starting_price = BetfairStartingPrice::new(
            InstrumentId::from("1.234-56789-0.0.BETFAIR"),
            Decimal::new(573, 2),
            UnixNanos::from(1_000_000_000_u64),
            UnixNanos::from(1_000_000_000_u64),
        );

        let json = serde_json::to_string(&starting_price).unwrap();
        let parsed: BetfairStartingPrice = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.instrument_id, starting_price.instrument_id);
        assert_eq!(parsed.bsp, Decimal::new(573, 2));
        assert_eq!(parsed.ts_event, starting_price.ts_event);
        assert_eq!(parsed.ts_init, starting_price.ts_init);
    }

    #[rstest]
    fn test_betfair_bsp_book_delta_decimal_json_roundtrip() {
        let delta = BetfairBspBookDelta::new(
            InstrumentId::from("1.234-56789-0.0.BETFAIR"),
            BookAction::Update,
            OrderSide::Buy,
            Decimal::new(1000, 0),
            Decimal::new(3338, 2),
            UnixNanos::from(1_000_000_000_u64),
            UnixNanos::from(1_000_000_000_u64),
        );

        let json = serde_json::to_string(&delta).unwrap();
        let parsed: BetfairBspBookDelta = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.instrument_id, delta.instrument_id);
        assert_eq!(parsed.action, delta.action);
        assert_eq!(parsed.side, delta.side);
        assert_eq!(parsed.price, Decimal::new(1000, 0));
        assert_eq!(parsed.size, Decimal::new(3338, 2));
        assert_eq!(parsed.ts_event, delta.ts_event);
        assert_eq!(parsed.ts_init, delta.ts_init);
    }

    #[rstest]
    fn test_betfair_order_voided_decimal_json_roundtrip() {
        let voided = BetfairOrderVoided::new(
            InstrumentId::from("1.234-56789-0.0.BETFAIR"),
            "client-001".to_string(),
            "430069890490".to_string(),
            Decimal::new(40, 0),
            Decimal::new(25, 1),
            Decimal::new(100, 0),
            "BACK".to_string(),
            Some(Decimal::new(25, 1)),
            Some(Decimal::new(60, 0)),
            "VAR".to_string(),
            UnixNanos::from(1_000_000_000_u64),
            UnixNanos::from(1_000_000_000_u64),
        );

        let json = serde_json::to_string(&voided).unwrap();
        let parsed: BetfairOrderVoided = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.instrument_id, voided.instrument_id);
        assert_eq!(parsed.client_order_id, voided.client_order_id);
        assert_eq!(parsed.venue_order_id, voided.venue_order_id);
        assert_eq!(parsed.size_voided, Decimal::new(40, 0));
        assert_eq!(parsed.price, Decimal::new(25, 1));
        assert_eq!(parsed.size, Decimal::new(100, 0));
        assert_eq!(parsed.side, "BACK");
        assert_eq!(parsed.avg_price_matched, Some(Decimal::new(25, 1)));
        assert_eq!(parsed.size_matched, Some(Decimal::new(60, 0)));
        assert_eq!(parsed.reason, "VAR");
        assert_eq!(parsed.ts_event, voided.ts_event);
        assert_eq!(parsed.ts_init, voided.ts_init);
    }
}
