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

//! The shared news item decoder and strategy event.

use std::{any::Any, sync::Arc};

use jiff::Timestamp;
use nautilus_core::{UnixNanos, datetime::try_datetime_to_unix_nanos};
#[cfg(feature = "python")]
use nautilus_model::data::custom::clone_pyclass_to_pyobject;
use nautilus_model::data::{CustomData, CustomDataTrait, HasTsInit};
use nautilus_serialization::arrow_custom_data;
#[cfg(feature = "python")]
use pyo3::prelude::*;
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;
use strum::{Display, EnumString};

const BASIS_PUBLISHER: &str = "publisher";

/// A news item, such as an article or press release, carried as Nautilus custom data.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[arrow_custom_data]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.gridnews",
        frozen,
        eq,
        hash,
        from_py_object
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.gridnews")
)]
pub struct GridNewsEvent {
    /// The provider's item identifier.
    pub id: String,
    /// Whether the item is an article, a press release, or another provider kind.
    #[custom_data_field(native_enum)]
    pub kind: GridNewsKind,
    /// The item headline.
    pub title: String,
    /// The article excerpt or press release text, when supplied.
    pub description: Option<String>,
    /// The original item's URL, when supplied.
    pub source_url: Option<String>,
    /// The provider's original source metadata, when supplied.
    #[custom_data_field(serde)]
    pub source: Option<GridNewsSource>,
    /// Provider symbol tags, in the order supplied.
    #[custom_data_field(serde)]
    pub symbols: Vec<String>,
    /// The provider's ordering time, which can be an estimate.
    pub published_at: Option<UnixNanos>,
    /// The provider's basis for the ordering time. Only `publisher` identifies publisher time.
    pub published_at_basis: Option<String>,
    /// When the provider queued the item for ingestion, when supplied.
    pub detected_at: Option<UnixNanos>,
    /// When the provider created the catalog row, when supplied.
    pub cataloged_at: Option<UnixNanos>,
    /// The trusted publisher time, or the detection, catalog, or observation time in that order.
    pub ts_event: UnixNanos,
    /// Local observation time for the live item or historical response.
    pub ts_init: UnixNanos,
    /// Whether the provider marks the item as withheld from its stream.
    #[serde(default)]
    pub withheld: bool,
}

impl GridNewsEvent {
    pub(crate) fn matches_symbol(&self, symbol: &str) -> bool {
        self.symbols.iter().any(|tag| symbols_match(tag, symbol))
    }
}

// GridNews uppercases symbols with Unicode rules, rewrites a share class hyphen as a dot, and
// drops a trailing dot, such as `brk-b` to `BRK.B`. Symbols compare in that form and keep other
// punctuation, so `NBAYA` and `NBAY.A` stay distinct.
pub(crate) fn symbols_match(left: &str, right: &str) -> bool {
    symbol_key(left).eq(symbol_key(right))
}

fn symbol_key(symbol: &str) -> impl Iterator<Item = char> + '_ {
    symbol
        .trim_end_matches(['.', '-'])
        .chars()
        .flat_map(char::to_uppercase)
        .map(|c| if c == '-' { '.' } else { c })
}

impl HasTsInit for GridNewsEvent {
    fn ts_init(&self) -> UnixNanos {
        self.ts_init
    }
}

impl CustomDataTrait for GridNewsEvent {
    fn type_name(&self) -> &'static str {
        Self::type_name_static()
    }

    fn as_any(&self) -> &dyn Any {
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
        other.as_any().downcast_ref::<Self>() == Some(self)
    }

    #[cfg(feature = "python")]
    fn to_pyobject(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        clone_pyclass_to_pyobject(self, py)
    }

    fn type_name_static() -> &'static str {
        "GridNewsEvent"
    }

    fn from_json(value: Value) -> anyhow::Result<Arc<dyn CustomDataTrait>> {
        let event: Self = serde_json::from_value(value)?;
        Ok(Arc::new(event))
    }
}

impl From<GridNewsEvent> for CustomData {
    fn from(event: GridNewsEvent) -> Self {
        let data = Arc::new(event);
        Self::from_arc(data)
    }
}

/// The kind of news item supplied by the provider.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Display, EnumString, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum GridNewsKind {
    /// A news article.
    #[default]
    Article,
    /// A press release.
    PressRelease,
    /// A provider kind this adapter does not recognize.
    #[serde(other)]
    Other,
}

impl GridNewsKind {
    /// Returns the serialized name of the kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Article => "article",
            Self::PressRelease => "press_release",
            Self::Other => "other",
        }
    }
}

/// The original source reported by the provider.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.gridnews",
        frozen,
        eq,
        hash,
        from_py_object
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.gridnews")
)]
pub struct GridNewsSource {
    /// The provider's source identifier, when supplied.
    pub id: Option<String>,
    /// The source display name, when supplied.
    pub name: Option<String>,
}

/// A search item or streamed news payload, before conversion to custom data.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GridNewsItem {
    id: String,
    #[serde(default, rename = "event")]
    kind: GridNewsKind,
    title: String,
    description: Option<String>,
    source_url: Option<String>,
    source: Option<GridNewsSource>,
    symbols: Option<Vec<String>>,
    timestamp: Option<GridNewsTimestamp>,
    stream: Option<GridNewsBroadcast>,
}

impl GridNewsItem {
    pub(crate) fn cataloged_at(&self) -> Option<UnixNanos> {
        self.timestamp.as_ref()?.cataloged_at
    }

    pub(crate) fn is_withheld(&self) -> bool {
        self.stream.as_ref().and_then(|stream| stream.broadcast) == Some(false)
    }

    /// Converts the item using the local adapter clock at observation.
    ///
    /// # Errors
    ///
    /// Returns an error if the provider's item ID or title is blank.
    pub fn into_event(self, observed_at: UnixNanos) -> anyhow::Result<GridNewsEvent> {
        check_required_text(&self.id, &self.title)?;

        let withheld = self.is_withheld();
        let timestamp = self.timestamp.unwrap_or_default();
        let publisher_time = timestamp
            .published_at
            .filter(|_| timestamp.basis.as_deref() == Some(BASIS_PUBLISHER));
        let ts_event = publisher_time
            .or(timestamp.detected_at)
            .or(timestamp.cataloged_at)
            .unwrap_or(observed_at);
        let symbols = self.symbols.unwrap_or_default();

        Ok(GridNewsEvent {
            id: self.id,
            kind: self.kind,
            title: self.title,
            description: self.description,
            source_url: self.source_url,
            source: self.source,
            symbols,
            published_at: timestamp.published_at,
            published_at_basis: timestamp.basis,
            detected_at: timestamp.detected_at,
            cataloged_at: timestamp.cataloged_at,
            ts_event,
            ts_init: observed_at,
            withheld,
        })
    }
}

pub(crate) fn check_required_text(id: &str, title: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!id.trim().is_empty(), "GridNews item ID is blank");
    anyhow::ensure!(!title.trim().is_empty(), "GridNews item title is blank");
    Ok(())
}

#[derive(Debug, Deserialize)]
struct GridNewsBroadcast {
    broadcast: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GridNewsTimestamp {
    #[serde(default, deserialize_with = "deserialize_timestamp")]
    published_at: Option<UnixNanos>,
    basis: Option<String>,
    #[serde(default, deserialize_with = "deserialize_timestamp")]
    detected_at: Option<UnixNanos>,
    #[serde(default, deserialize_with = "deserialize_timestamp")]
    cataloged_at: Option<UnixNanos>,
}

fn deserialize_timestamp<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<UnixNanos>, D::Error> {
    Option::<Timestamp>::deserialize(deserializer)?
        .map(try_datetime_to_unix_nanos)
        .transpose()
        .map_err(de::Error::custom)
}

#[cfg(test)]
mod tests {
    use nautilus_model::data::{Data, ensure_custom_data_json_registered};
    use nautilus_serialization::arrow::{DecodeDataFromRecordBatch, EncodeToRecordBatch};
    use rstest::rstest;

    use super::*;

    const OBSERVED_AT: UnixNanos = UnixNanos::new(1_795_104_000_000_000_000);

    #[rstest]
    #[case::article(
        include_str!("../test_data/article.json"),
        GridNewsEvent {
            id: "news-4ca27".to_owned(),
            kind: GridNewsKind::Article,
            title: "North Bay Energy forecasts higher output".to_owned(),
            description: Some("The company revised its production outlook for the next quarter.".to_owned()),
            source_url: Some("https://market.example/news/north-bay".to_owned()),
            source: Some(GridNewsSource {
                id: Some("market-desk".to_owned()),
                name: Some("Market Desk".to_owned()),
            }),
            symbols: vec!["NBAY".to_owned(), "NBAY.A".to_owned()],
            published_at: Some(UnixNanos::new(1_795_096_800_123_000_000)),
            published_at_basis: Some("publisher".to_owned()),
            detected_at: Some(UnixNanos::new(1_795_096_804_234_000_000)),
            cataloged_at: Some(UnixNanos::new(1_795_096_805_456_000_000)),
            ts_event: UnixNanos::new(1_795_096_800_123_000_000),
            ts_init: OBSERVED_AT,
            withheld: false,
        }
    )]
    #[case::press_release(
        include_str!("../test_data/press_release.json"),
        GridNewsEvent {
            id: "pr-8db31".to_owned(),
            kind: GridNewsKind::PressRelease,
            title: "Osprey Robotics opens a second assembly plant".to_owned(),
            description: Some("The new site adds two assembly lines.\n\nOperations begin next month.".to_owned()),
            source_url: Some("https://wire.example/releases/osprey".to_owned()),
            source: Some(GridNewsSource {
                id: Some("industry-wire".to_owned()),
                name: Some("Industry Wire".to_owned()),
            }),
            symbols: vec!["OSPY".to_owned()],
            published_at: Some(UnixNanos::new(1_795_101_000_500_000_000)),
            published_at_basis: Some("estimated".to_owned()),
            detected_at: Some(UnixNanos::new(1_795_100_965_600_000_000)),
            cataloged_at: Some(UnixNanos::new(1_795_100_966_800_000_000)),
            ts_event: UnixNanos::new(1_795_100_965_600_000_000),
            ts_init: OBSERVED_AT,
            withheld: false,
        }
    )]
    #[case::missing_metadata(
        include_str!("../test_data/article_minimal.json"),
        GridNewsEvent {
            id: "news-50172".to_owned(),
            kind: GridNewsKind::Article,
            title: "Central bank updates its calendar".to_owned(),
            description: None,
            source_url: None,
            source: None,
            symbols: Vec::new(),
            published_at: None,
            published_at_basis: None,
            detected_at: None,
            cataloged_at: None,
            ts_event: OBSERVED_AT,
            ts_init: OBSERVED_AT,
            withheld: false,
        }
    )]
    fn test_news_conversion(#[case] json: &str, #[case] expected: GridNewsEvent) {
        let item: GridNewsItem = serde_json::from_str(json).unwrap();
        let event = item.into_event(OBSERVED_AT).unwrap();
        let custom = CustomData::from(event);

        assert_eq!(custom.data_type.type_name(), "GridNewsEvent");
        assert_eq!(custom.ts_init(), OBSERVED_AT);
        assert_eq!(custom.data.ts_event(), expected.ts_event);
        assert_eq!(
            custom.data.as_any().downcast_ref::<GridNewsEvent>(),
            Some(&expected),
        );
    }

    #[rstest]
    fn test_rejects_non_string_item_id() {
        let json = include_str!("../test_data/article_invalid.json");
        let err = serde_json::from_str::<GridNewsItem>(json).unwrap_err();

        assert!(err.is_data());
        assert!(err.to_string().contains("expected a string"));
    }

    #[rstest]
    fn test_uses_catalog_time_when_publisher_and_detection_times_are_unavailable() {
        let mut json: Value =
            serde_json::from_str(include_str!("../test_data/article.json")).unwrap();
        json["timestamp"]["basis"] = Value::String("unknown".to_owned());
        json["timestamp"]["detectedAt"] = Value::Null;
        let item: GridNewsItem = serde_json::from_value(json).unwrap();
        let event = item.into_event(OBSERVED_AT).unwrap();
        let cataloged_at = UnixNanos::new(1_795_096_805_456_000_000);

        assert_eq!(event.ts_event, cataloged_at);
        assert_eq!(event.cataloged_at, Some(cataloged_at));
        assert_eq!(event.ts_init, OBSERVED_AT);
    }

    #[rstest]
    #[case::invalid_format("not-a-timestamp", "parse four digit integer as year")]
    #[case::before_epoch("1969-12-31T23:59:59Z", "cannot be negative")]
    #[case::past_range("9999-01-01T00:00:00Z", "out of range")]
    fn test_rejects_invalid_catalog_time(#[case] value: &str, #[case] expected: &str) {
        let mut json: Value =
            serde_json::from_str(include_str!("../test_data/article.json")).unwrap();
        json["timestamp"]["catalogedAt"] = Value::String(value.to_owned());
        let err = serde_json::from_value::<GridNewsItem>(json).unwrap_err();

        assert!(err.to_string().contains(expected), "{err}");
    }

    #[rstest]
    #[case::id("id", "GridNews item ID is blank")]
    #[case::title("title", "GridNews item title is blank")]
    fn test_rejects_blank_required_text(#[case] field: &str, #[case] expected: &str) {
        let mut json: Value =
            serde_json::from_str(include_str!("../test_data/article.json")).unwrap();
        json[field] = Value::String(" ".to_owned());
        let item: GridNewsItem = serde_json::from_value(json).unwrap();
        let err = item.into_event(OBSERVED_AT).unwrap_err();

        assert_eq!(err.to_string(), expected);
    }

    #[rstest]
    fn test_marks_item_withheld_from_stream() {
        let mut json: Value =
            serde_json::from_str(include_str!("../test_data/article.json")).unwrap();
        json["stream"] =
            serde_json::json!({"broadcast": false, "reason": "below_quality_threshold"});
        let item: GridNewsItem = serde_json::from_value(json).unwrap();
        let event = item.into_event(OBSERVED_AT).unwrap();

        assert!(event.withheld);
    }

    #[rstest]
    fn test_decodes_event_json_without_withheld() {
        let item: GridNewsItem =
            serde_json::from_str(include_str!("../test_data/article.json")).unwrap();
        let event = item.into_event(OBSERVED_AT).unwrap();
        let mut json = serde_json::to_value(&event).unwrap();
        json.as_object_mut().unwrap().remove("withheld").unwrap();
        let decoded: GridNewsEvent = serde_json::from_value(json).unwrap();

        assert_eq!(decoded, event);
    }

    #[rstest]
    fn test_custom_data_json_roundtrip() {
        ensure_custom_data_json_registered::<GridNewsEvent>().unwrap();
        let item: GridNewsItem =
            serde_json::from_str(include_str!("../test_data/article.json")).unwrap();
        let mut event = item.into_event(OBSERVED_AT).unwrap();
        event.withheld = true;
        let original = CustomData::from(event);
        let json = serde_json::to_vec(&original).unwrap();
        let decoded = CustomData::from_json_bytes(&json).unwrap();
        let cloned = CustomData::new(original.data.clone_arc(), original.data_type.clone());

        assert_eq!(decoded, original);
        assert_eq!(cloned, original);
    }

    #[rstest]
    #[case::press_release(include_str!("../test_data/press_release.json"))]
    #[case::missing_metadata(include_str!("../test_data/article_minimal.json"))]
    fn test_arrow_roundtrip(#[case] json: &str) {
        let item: GridNewsItem = serde_json::from_str(json).unwrap();
        let event = item.into_event(OBSERVED_AT).unwrap();
        let metadata = event.metadata();
        let batch = GridNewsEvent::encode_batch(&metadata, std::slice::from_ref(&event)).unwrap();
        let decoded = GridNewsEvent::decode_data_batch(&metadata, batch).unwrap();

        assert_eq!(decoded, vec![Data::Custom(CustomData::from(event))]);
    }

    #[rstest]
    fn test_unknown_kind_decodes_as_other() {
        let mut json: Value =
            serde_json::from_str(include_str!("../test_data/article.json")).unwrap();
        json["event"] = Value::String("earnings_call".to_owned());
        let item: GridNewsItem = serde_json::from_value(json).unwrap();
        let event = item.into_event(OBSERVED_AT).unwrap();
        let mut expected =
            serde_json::from_str::<GridNewsItem>(include_str!("../test_data/article.json"))
                .unwrap()
                .into_event(OBSERVED_AT)
                .unwrap();
        expected.kind = GridNewsKind::Other;

        assert_eq!(event, expected);
    }

    #[rstest]
    #[case::article(GridNewsKind::Article, "article")]
    #[case::press_release(GridNewsKind::PressRelease, "press_release")]
    #[case::other(GridNewsKind::Other, "other")]
    fn test_kind_name_matches_serialization(#[case] kind: GridNewsKind, #[case] expected: &str) {
        assert_eq!(kind.as_str(), expected);
        assert_eq!(kind.to_string(), expected);
        assert_eq!(expected.parse::<GridNewsKind>().unwrap(), kind);
        assert_eq!(
            serde_json::to_value(kind).unwrap(),
            Value::String(expected.to_owned())
        );
    }

    #[rstest]
    #[case::separator_rewrite("BRK-B", "BRK.B", true)]
    #[case::trailing_separator("BRK.B.", "BRK.B", true)]
    #[case::lowercase("nbay", "NBAY", true)]
    #[case::unicode_uppercase("\u{e4}PPL", "\u{c4}PPL", true)]
    #[case::unicode_expansion("\u{df}", "SS", true)]
    #[case::share_class("NBAY", "NBAY.A", false)]
    #[case::internal_separator("NBAYA", "NBAY.A", false)]
    #[case::other_symbol("NBAY", "OSPY", false)]
    fn test_symbols_match_provider_canonical_form(
        #[case] left: &str,
        #[case] right: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(symbols_match(left, right), expected);
    }
}
