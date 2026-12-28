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

//! Arrow serialization for BinaryOption instruments.

use std::{borrow::Borrow, collections::HashMap, str::FromStr, sync::Arc};

use arrow::{
    array::{Array, StringArray, StringBuilder, UInt8Array, UInt64Array},
    datatypes::{DataType, Field, Schema},
    error::ArrowError,
    record_batch::RecordBatch,
};
use nautilus_model::{
    enums::AssetClass,
    identifiers::{InstrumentId, Symbol},
    instruments::{
        binary_option::BinaryOption,
        tick_scheme::{
            FixedTickScheme, TickScheme, TickSchemeError, TieredTickScheme, get_tick_scheme,
            register_tick_scheme,
        },
    },
    types::{price::Price, quantity::Quantity},
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use ustr::Ustr;

use super::{
    decode_info, encode_info, optional_money_value, optional_parsed_value, optional_str_value,
    validate_required_instrument_columns,
};
use crate::arrow::{
    ArrowSchemaProvider, EncodeToRecordBatch, EncodingError, KEY_INSTRUMENT_ID,
    KEY_PRICE_PRECISION, KEY_SIZE_PRECISION, extract_column, extract_column_by_name,
    extract_optional_string_column_by_name, json_string_field, metadata_with_type_name,
    optional_ustr_value, record_batch_with_timestamps, record_batch_with_u64_timestamps,
    timestamp_data_type,
};

impl ArrowSchemaProvider for BinaryOption {
    fn get_schema(metadata: Option<HashMap<String, String>>) -> Schema {
        let fields = vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("raw_symbol", DataType::Utf8, false),
            Field::new("asset_class", DataType::Utf8, false),
            Field::new("currency", DataType::Utf8, false),
            Field::new("price_precision", DataType::UInt8, false),
            Field::new("size_precision", DataType::UInt8, false),
            Field::new("price_increment", DataType::Utf8, false),
            Field::new("size_increment", DataType::Utf8, false),
            Field::new("activation_ns", timestamp_data_type(), false),
            Field::new("expiration_ns", timestamp_data_type(), false),
            Field::new("outcome", DataType::Utf8, true), // nullable
            Field::new("description", DataType::Utf8, true), // nullable
            Field::new("max_quantity", DataType::Utf8, true), // nullable
            Field::new("min_quantity", DataType::Utf8, true), // nullable
            Field::new("max_notional", DataType::Utf8, true), // nullable
            Field::new("min_notional", DataType::Utf8, true), // nullable
            Field::new("max_price", DataType::Utf8, true), // nullable
            Field::new("min_price", DataType::Utf8, true), // nullable
            Field::new("margin_init", DataType::Utf8, false),
            Field::new("margin_maint", DataType::Utf8, false),
            Field::new("tick_scheme", DataType::Utf8, true),
            json_string_field("info", true),
            Field::new("ts_event", timestamp_data_type(), false),
            Field::new("ts_init", timestamp_data_type(), false),
            Field::new("event_id", DataType::Utf8, true),
            json_string_field("tick_scheme_definition", true),
        ];

        Schema::new_with_metadata(fields, metadata_with_type_name("BinaryOption", metadata))
    }
}

impl EncodeToRecordBatch for BinaryOption {
    fn encode_batch<T>(
        #[allow(unused)] metadata: &HashMap<String, String>,
        data: &[T],
    ) -> Result<RecordBatch, ArrowError>
    where
        T: std::borrow::Borrow<Self>,
    {
        let mut id_builder = StringBuilder::new();
        let mut raw_symbol_builder = StringBuilder::new();
        let mut asset_class_builder = StringBuilder::new();
        let mut currency_builder = StringBuilder::new();
        let mut price_precision_builder = UInt8Array::builder(data.len());
        let mut size_precision_builder = UInt8Array::builder(data.len());
        let mut price_increment_builder = StringBuilder::new();
        let mut size_increment_builder = StringBuilder::new();
        let mut activation_ns_builder = UInt64Array::builder(data.len());
        let mut expiration_ns_builder = UInt64Array::builder(data.len());
        let mut outcome_builder = StringBuilder::new();
        let mut event_id_builder = StringBuilder::new();
        let mut description_builder = StringBuilder::new();
        let mut max_quantity_builder = StringBuilder::new();
        let mut min_quantity_builder = StringBuilder::new();
        let mut max_notional_builder = StringBuilder::new();
        let mut min_notional_builder = StringBuilder::new();
        let mut max_price_builder = StringBuilder::new();
        let mut min_price_builder = StringBuilder::new();
        let mut margin_init_builder = StringBuilder::new();
        let mut margin_maint_builder = StringBuilder::new();
        let mut tick_scheme_builder = StringBuilder::new();
        let mut info_builder = StringBuilder::new();
        let mut ts_event_builder = UInt64Array::builder(data.len());
        let mut ts_init_builder = UInt64Array::builder(data.len());
        let mut tick_scheme_definition_builder = StringBuilder::new();

        for bo in data.iter().map(Borrow::borrow) {
            id_builder.append_value(bo.id.to_string());
            raw_symbol_builder.append_value(bo.raw_symbol);
            asset_class_builder.append_value(bo.asset_class);
            currency_builder.append_value(bo.currency.to_string());
            price_precision_builder.append_value(bo.price_precision);
            size_precision_builder.append_value(bo.size_precision);
            price_increment_builder.append_value(bo.price_increment.to_string());
            size_increment_builder.append_value(bo.size_increment.to_string());
            activation_ns_builder.append_value(bo.activation_ns.as_u64());
            expiration_ns_builder.append_value(bo.expiration_ns.as_u64());

            outcome_builder.append_option(bo.outcome);

            description_builder.append_option(bo.description);

            max_quantity_builder.append_option(bo.max_quantity.map(|max_qty| max_qty.to_string()));

            min_quantity_builder.append_option(bo.min_quantity.map(|min_qty| min_qty.to_string()));

            max_notional_builder
                .append_option(bo.max_notional.map(|max_notional| max_notional.to_string()));

            min_notional_builder
                .append_option(bo.min_notional.map(|min_notional| min_notional.to_string()));

            max_price_builder.append_option(bo.max_price.map(|max_price| max_price.to_string()));

            min_price_builder.append_option(bo.min_price.map(|min_price| min_price.to_string()));

            margin_init_builder.append_value(bo.margin_init.to_string());
            margin_maint_builder.append_value(bo.margin_maint.to_string());

            if let Some(tick_scheme) = bo.tick_scheme {
                tick_scheme_builder.append_value(tick_scheme);

                let scheme = get_tick_scheme(tick_scheme.as_str()).ok_or_else(|| {
                    ArrowError::InvalidArgumentError(format!("Unknown tick scheme {tick_scheme}"))
                })?;

                // An open-ended scheme is defined by its name, and a definition of its expanded
                // ticks would lose the tail
                if matches!(&scheme, TickScheme::Tiered(tiered) if tiered.is_open_ended()) {
                    tick_scheme_definition_builder.append_null();
                } else {
                    let definition = TickSchemeDefinition::from(scheme);
                    let json = serde_json::to_string(&definition)
                        .map_err(|e| ArrowError::InvalidArgumentError(e.to_string()))?;
                    tick_scheme_definition_builder.append_value(json);
                }
            } else {
                tick_scheme_builder.append_null();
                tick_scheme_definition_builder.append_null();
            }

            event_id_builder.append_option(bo.event_id.as_ref().map(Ustr::as_str));

            info_builder.append_option(encode_info(bo.info.as_ref())?);

            ts_event_builder.append_value(bo.ts_event.as_u64());
            ts_init_builder.append_value(bo.ts_init.as_u64());
        }

        record_batch_with_timestamps(
            Self::get_schema(Some(metadata.clone())).into(),
            vec![
                Arc::new(id_builder.finish()),
                Arc::new(raw_symbol_builder.finish()),
                Arc::new(asset_class_builder.finish()),
                Arc::new(currency_builder.finish()),
                Arc::new(price_precision_builder.finish()),
                Arc::new(size_precision_builder.finish()),
                Arc::new(price_increment_builder.finish()),
                Arc::new(size_increment_builder.finish()),
                Arc::new(activation_ns_builder.finish()),
                Arc::new(expiration_ns_builder.finish()),
                Arc::new(outcome_builder.finish()),
                Arc::new(description_builder.finish()),
                Arc::new(max_quantity_builder.finish()),
                Arc::new(min_quantity_builder.finish()),
                Arc::new(max_notional_builder.finish()),
                Arc::new(min_notional_builder.finish()),
                Arc::new(max_price_builder.finish()),
                Arc::new(min_price_builder.finish()),
                Arc::new(margin_init_builder.finish()),
                Arc::new(margin_maint_builder.finish()),
                Arc::new(tick_scheme_builder.finish()),
                Arc::new(info_builder.finish()),
                Arc::new(ts_event_builder.finish()),
                Arc::new(ts_init_builder.finish()),
                Arc::new(event_id_builder.finish()),
                Arc::new(tick_scheme_definition_builder.finish()),
            ],
        )
    }

    fn metadata(&self) -> HashMap<String, String> {
        let mut metadata = HashMap::new();
        metadata.insert(KEY_INSTRUMENT_ID.to_string(), self.id.to_string());
        metadata.insert(
            KEY_PRICE_PRECISION.to_string(),
            self.price_precision.to_string(),
        );
        metadata.insert(
            KEY_SIZE_PRECISION.to_string(),
            self.size_precision.to_string(),
        );
        metadata
    }
}

/// Decodes [`BinaryOption`] instruments from a record batch.
///
/// Not a [`DecodeFromRecordBatch`] implementation because that trait requires `Into<Data>`.
///
/// # Errors
///
/// Returns an error if the record batch cannot be decoded.
///
/// [`DecodeFromRecordBatch`]: crate::arrow::DecodeFromRecordBatch
pub fn decode_binary_option_batch(
    metadata: &HashMap<String, String>,
    record_batch: &RecordBatch,
) -> Result<Vec<BinaryOption>, EncodingError> {
    validate_required_instrument_columns::<BinaryOption>(metadata, record_batch)?;
    let record_batch = record_batch_with_u64_timestamps(record_batch)?;
    let record_batch = &record_batch;
    let event_id_values = extract_optional_string_column_by_name(record_batch, "event_id")?;
    let tick_scheme_definition_values =
        extract_optional_string_column_by_name(record_batch, "tick_scheme_definition")?;
    let cols = record_batch.columns();
    let num_rows = record_batch.num_rows();

    let id_values = extract_column::<StringArray>(cols, "id", 0, DataType::Utf8)?;
    let raw_symbol_values = extract_column::<StringArray>(cols, "raw_symbol", 1, DataType::Utf8)?;
    let asset_class_values = extract_column::<StringArray>(cols, "asset_class", 2, DataType::Utf8)?;
    let currency_values = extract_column::<StringArray>(cols, "currency", 3, DataType::Utf8)?;
    let price_precision_values =
        extract_column::<UInt8Array>(cols, "price_precision", 4, DataType::UInt8)?;
    let size_precision_values =
        extract_column::<UInt8Array>(cols, "size_precision", 5, DataType::UInt8)?;
    let price_increment_values =
        extract_column::<StringArray>(cols, "price_increment", 6, DataType::Utf8)?;
    let size_increment_values =
        extract_column::<StringArray>(cols, "size_increment", 7, DataType::Utf8)?;
    let activation_ns_values =
        extract_column::<UInt64Array>(cols, "activation_ns", 8, DataType::UInt64)?;
    let expiration_ns_values =
        extract_column::<UInt64Array>(cols, "expiration_ns", 9, DataType::UInt64)?;
    let outcome_values = cols
        .get(10)
        .ok_or_else(|| EncodingError::MissingColumn("outcome", 10))?;
    let description_values = cols
        .get(11)
        .ok_or_else(|| EncodingError::MissingColumn("description", 11))?;
    let max_quantity_values = cols
        .get(12)
        .ok_or_else(|| EncodingError::MissingColumn("max_quantity", 12))?;
    let min_quantity_values = cols
        .get(13)
        .ok_or_else(|| EncodingError::MissingColumn("min_quantity", 13))?;
    let max_notional_values = extract_optional_string_column_by_name(record_batch, "max_notional")?;
    let min_notional_values = extract_optional_string_column_by_name(record_batch, "min_notional")?;
    let max_price_values = extract_optional_string_column_by_name(record_batch, "max_price")?;
    let min_price_values = extract_optional_string_column_by_name(record_batch, "min_price")?;
    let margin_init_values =
        extract_column::<StringArray>(cols, "margin_init", 18, DataType::Utf8)?;
    let margin_maint_values =
        extract_column::<StringArray>(cols, "margin_maint", 19, DataType::Utf8)?;
    let tick_scheme_values = extract_optional_string_column_by_name(record_batch, "tick_scheme")?;
    let info_values = extract_column_by_name::<StringArray>(record_batch, "info", DataType::Utf8)?;
    let ts_event_values =
        extract_column_by_name::<UInt64Array>(record_batch, "ts_event", DataType::UInt64)?;
    let ts_init_values =
        extract_column_by_name::<UInt64Array>(record_batch, "ts_init", DataType::UInt64)?;

    let mut result = Vec::with_capacity(num_rows);

    for i in 0..num_rows {
        let id = InstrumentId::from_str(id_values.value(i))
            .map_err(|e| EncodingError::ParseError("id", format!("row {i}: {e}")))?;
        let raw_symbol = Symbol::from(raw_symbol_values.value(i));
        let asset_class = AssetClass::from_str(asset_class_values.value(i))
            .map_err(|e| EncodingError::ParseError("asset_class", format!("row {i}: {e}")))?;
        let currency = super::decode_currency(
            currency_values.value(i),
            "currency",
            "binary_option.currency",
            i,
        )?;
        let price_prec = price_precision_values.value(i);
        let size_prec = size_precision_values.value(i);

        let price_increment = Price::from_str(price_increment_values.value(i))
            .map_err(|e| EncodingError::ParseError("price_increment", format!("row {i}: {e}")))?;
        let size_increment = Quantity::from_str(size_increment_values.value(i))
            .map_err(|e| EncodingError::ParseError("size_increment", format!("row {i}: {e}")))?;

        let activation_ns = nautilus_core::UnixNanos::from(activation_ns_values.value(i));
        let expiration_ns = nautilus_core::UnixNanos::from(expiration_ns_values.value(i));

        let margin_init = Decimal::from_str(margin_init_values.value(i))
            .map_err(|e| EncodingError::ParseError("margin_init", format!("row {i}: {e}")))?;
        let margin_maint = Decimal::from_str(margin_maint_values.value(i))
            .map_err(|e| EncodingError::ParseError("margin_maint", format!("row {i}: {e}")))?;

        let max_quantity = optional_parsed_value(Some(max_quantity_values), "max_quantity", i)?;

        let min_quantity = optional_parsed_value(Some(min_quantity_values), "min_quantity", i)?;

        let outcome = optional_str_value(Some(outcome_values), "outcome", i)?.map(Ustr::from);

        let description =
            optional_str_value(Some(description_values), "description", i)?.map(Ustr::from);

        let info = decode_info(info_values, i)?;

        let ts_event = nautilus_core::UnixNanos::from(ts_event_values.value(i));
        let ts_init = nautilus_core::UnixNanos::from(ts_init_values.value(i));

        let tick_scheme = optional_ustr_value(tick_scheme_values, i);
        tick_scheme_definition_values
            .filter(|column| !column.is_null(i))
            .map(|column| restore_tick_scheme(tick_scheme, column.value(i)))
            .transpose()
            .map_err(|e| {
                EncodingError::ParseError("tick_scheme_definition", format!("row {i}: {e}"))
            })?;

        let max_notional = optional_money_value(max_notional_values, "max_notional", i)?;

        let min_notional = optional_money_value(min_notional_values, "min_notional", i)?;

        let binary_option = BinaryOption::builder()
            .instrument_id(id)
            .raw_symbol(raw_symbol)
            .asset_class(asset_class)
            .currency(currency)
            .activation_ns(activation_ns)
            .expiration_ns(expiration_ns)
            .price_precision(price_prec)
            .size_precision(size_prec)
            .price_increment(price_increment)
            .size_increment(size_increment)
            .maybe_outcome(outcome)
            .maybe_description(description)
            .maybe_max_quantity(max_quantity)
            .maybe_min_quantity(min_quantity)
            .maybe_max_notional(max_notional)
            .maybe_min_notional(min_notional)
            .maybe_max_price(optional_parsed_value(max_price_values, "max_price", i)?)
            .maybe_min_price(optional_parsed_value(min_price_values, "min_price", i)?)
            .margin_init(margin_init)
            .margin_maint(margin_maint)
            .maybe_tick_scheme(tick_scheme)
            .maybe_event_id(optional_ustr_value(event_id_values, i))
            .maybe_info(info)
            .ts_event(ts_event)
            .ts_init(ts_init)
            .build()
            .map_err(|e| super::instrument_validation_error::<BinaryOption>(i, e))?;

        result.push(binary_option);
    }

    Ok(result)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum TickSchemeDefinition {
    Fixed { tick: Price },
    Tiered { ticks: Vec<Price>, precision: u8 },
    Betfair,
    Crypto,
    SignificantFigures,
}

impl From<TickScheme> for TickSchemeDefinition {
    fn from(scheme: TickScheme) -> Self {
        match scheme {
            TickScheme::Fixed(scheme) => Self::Fixed {
                tick: scheme.tick(),
            },
            TickScheme::Tiered(scheme) => Self::Tiered {
                ticks: scheme.ticks(),
                precision: scheme.precision(),
            },
            TickScheme::Betfair => Self::Betfair,
            TickScheme::Crypto => Self::Crypto,
            TickScheme::SignificantFigures => Self::SignificantFigures,
        }
    }
}

impl TryFrom<TickSchemeDefinition> for TickScheme {
    type Error = TickSchemeError;

    fn try_from(definition: TickSchemeDefinition) -> Result<Self, Self::Error> {
        match definition {
            TickSchemeDefinition::Fixed { tick } => FixedTickScheme::new(tick).map(Self::Fixed),
            TickSchemeDefinition::Tiered { ticks, precision } => {
                TieredTickScheme::from_ticks(ticks, precision).map(Self::Tiered)
            }
            TickSchemeDefinition::Betfair => Ok(Self::Betfair),
            TickSchemeDefinition::Crypto => Ok(Self::Crypto),
            TickSchemeDefinition::SignificantFigures => Ok(Self::SignificantFigures),
        }
    }
}

fn restore_tick_scheme(name: Option<Ustr>, json: &str) -> anyhow::Result<()> {
    let name = name.ok_or_else(|| anyhow::anyhow!("definition has no tick scheme name"))?;
    let definition: TickSchemeDefinition = serde_json::from_str(json)?;
    let scheme = TickScheme::try_from(definition)?;

    if let Some(existing) = get_tick_scheme(name.as_str()) {
        anyhow::ensure!(
            existing == scheme,
            "conflicting definition for tick scheme {name}"
        );
        return Ok(());
    }

    match register_tick_scheme(name.as_str(), scheme.clone()) {
        Ok(()) => Ok(()),
        Err(TickSchemeError::DuplicateName { .. }) => {
            anyhow::ensure!(
                get_tick_scheme(name.as_str()).as_ref() == Some(&scheme),
                "conflicting definition for tick scheme {name}"
            );
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}
