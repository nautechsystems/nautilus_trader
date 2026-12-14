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

//! Arrow serialization for TokenizedAsset instruments.

use std::{borrow::Borrow, collections::HashMap, str::FromStr, sync::Arc};

use arrow::{
    array::{StringArray, StringBuilder, UInt8Array, UInt64Array},
    datatypes::{DataType, Field, Schema},
    error::ArrowError,
    record_batch::RecordBatch,
};
use nautilus_model::{
    enums::AssetClass,
    identifiers::{InstrumentId, Symbol},
    instruments::tokenized_asset::TokenizedAsset,
    types::{price::Price, quantity::Quantity},
};
use rust_decimal::Decimal;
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

impl ArrowSchemaProvider for TokenizedAsset {
    fn get_schema(metadata: Option<HashMap<String, String>>) -> Schema {
        let fields = vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("raw_symbol", DataType::Utf8, false),
            Field::new("asset_class", DataType::Utf8, false),
            Field::new("base_currency", DataType::Utf8, false),
            Field::new("quote_currency", DataType::Utf8, false),
            Field::new("isin", DataType::Utf8, true), // nullable
            Field::new("price_precision", DataType::UInt8, false),
            Field::new("size_precision", DataType::UInt8, false),
            Field::new("price_increment", DataType::Utf8, false),
            Field::new("size_increment", DataType::Utf8, false),
            Field::new("multiplier", DataType::Utf8, false),
            Field::new("lot_size", DataType::Utf8, true), // nullable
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
        ];

        Schema::new_with_metadata(fields, metadata_with_type_name("TokenizedAsset", metadata))
    }
}

impl EncodeToRecordBatch for TokenizedAsset {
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
        let mut base_currency_builder = StringBuilder::new();
        let mut quote_currency_builder = StringBuilder::new();
        let mut isin_builder = StringBuilder::new();
        let mut price_precision_builder = UInt8Array::builder(data.len());
        let mut size_precision_builder = UInt8Array::builder(data.len());
        let mut price_increment_builder = StringBuilder::new();
        let mut size_increment_builder = StringBuilder::new();
        let mut multiplier_builder = StringBuilder::new();
        let mut lot_size_builder = StringBuilder::new();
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

        for ta in data.iter().map(Borrow::borrow) {
            id_builder.append_value(ta.id.to_string());
            raw_symbol_builder.append_value(ta.raw_symbol);
            asset_class_builder.append_value(ta.asset_class.as_ref());
            base_currency_builder.append_value(ta.base_currency.to_string());
            quote_currency_builder.append_value(ta.quote_currency.to_string());

            if let Some(isin) = ta.isin {
                isin_builder.append_value(isin.as_str());
            } else {
                isin_builder.append_null();
            }

            price_precision_builder.append_value(ta.price_precision);
            size_precision_builder.append_value(ta.size_precision);
            price_increment_builder.append_value(ta.price_increment.to_string());
            size_increment_builder.append_value(ta.size_increment.to_string());
            multiplier_builder.append_value(ta.multiplier.to_string());

            lot_size_builder.append_option(ta.lot_size.map(|lot_size| lot_size.to_string()));

            max_quantity_builder.append_option(ta.max_quantity.map(|max_qty| max_qty.to_string()));

            min_quantity_builder.append_option(ta.min_quantity.map(|min_qty| min_qty.to_string()));

            max_notional_builder.append_option(ta.max_notional.map(|max_not| max_not.to_string()));

            min_notional_builder.append_option(ta.min_notional.map(|min_not| min_not.to_string()));

            max_price_builder.append_option(ta.max_price.map(|max_p| max_p.to_string()));

            min_price_builder.append_option(ta.min_price.map(|min_p| min_p.to_string()));

            margin_init_builder.append_value(ta.margin_init.to_string());
            margin_maint_builder.append_value(ta.margin_maint.to_string());

            tick_scheme_builder.append_option(ta.tick_scheme);

            info_builder.append_option(encode_info(ta.info.as_ref())?);

            ts_event_builder.append_value(ta.ts_event.as_u64());
            ts_init_builder.append_value(ta.ts_init.as_u64());
        }

        record_batch_with_timestamps(
            Self::get_schema(Some(metadata.clone())).into(),
            vec![
                Arc::new(id_builder.finish()),
                Arc::new(raw_symbol_builder.finish()),
                Arc::new(asset_class_builder.finish()),
                Arc::new(base_currency_builder.finish()),
                Arc::new(quote_currency_builder.finish()),
                Arc::new(isin_builder.finish()),
                Arc::new(price_precision_builder.finish()),
                Arc::new(size_precision_builder.finish()),
                Arc::new(price_increment_builder.finish()),
                Arc::new(size_increment_builder.finish()),
                Arc::new(multiplier_builder.finish()),
                Arc::new(lot_size_builder.finish()),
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

/// Decodes [`TokenizedAsset`] instruments from a record batch.
///
/// Not a [`DecodeFromRecordBatch`] implementation because that trait requires `Into<Data>`.
///
/// # Errors
///
/// Returns an error if the record batch cannot be decoded.
///
/// [`DecodeFromRecordBatch`]: crate::arrow::DecodeFromRecordBatch
pub fn decode_tokenized_asset_batch(
    metadata: &HashMap<String, String>,
    record_batch: &RecordBatch,
) -> Result<Vec<TokenizedAsset>, EncodingError> {
    validate_required_instrument_columns::<TokenizedAsset>(metadata, record_batch)?;
    let record_batch = record_batch_with_u64_timestamps(record_batch)?;
    let record_batch = &record_batch;
    let cols = record_batch.columns();
    let num_rows = record_batch.num_rows();

    let id_values = extract_column::<StringArray>(cols, "id", 0, DataType::Utf8)?;
    let raw_symbol_values = extract_column::<StringArray>(cols, "raw_symbol", 1, DataType::Utf8)?;
    let asset_class_values = extract_column::<StringArray>(cols, "asset_class", 2, DataType::Utf8)?;
    let base_currency_values =
        extract_column::<StringArray>(cols, "base_currency", 3, DataType::Utf8)?;
    let quote_currency_values =
        extract_column::<StringArray>(cols, "quote_currency", 4, DataType::Utf8)?;
    let isin_values = cols
        .get(5)
        .ok_or_else(|| EncodingError::MissingColumn("isin", 5))?;
    let price_precision_values =
        extract_column::<UInt8Array>(cols, "price_precision", 6, DataType::UInt8)?;
    let size_precision_values =
        extract_column::<UInt8Array>(cols, "size_precision", 7, DataType::UInt8)?;
    let price_increment_values =
        extract_column::<StringArray>(cols, "price_increment", 8, DataType::Utf8)?;
    let size_increment_values =
        extract_column::<StringArray>(cols, "size_increment", 9, DataType::Utf8)?;
    let multiplier_values = extract_column::<StringArray>(cols, "multiplier", 10, DataType::Utf8)?;
    let lot_size_values = cols
        .get(11)
        .ok_or_else(|| EncodingError::MissingColumn("lot_size", 11))?;
    let max_quantity_values = cols
        .get(12)
        .ok_or_else(|| EncodingError::MissingColumn("max_quantity", 12))?;
    let min_quantity_values = cols
        .get(13)
        .ok_or_else(|| EncodingError::MissingColumn("min_quantity", 13))?;
    let max_notional_values = cols
        .get(14)
        .ok_or_else(|| EncodingError::MissingColumn("max_notional", 14))?;
    let min_notional_values = cols
        .get(15)
        .ok_or_else(|| EncodingError::MissingColumn("min_notional", 15))?;
    let max_price_values = cols
        .get(16)
        .ok_or_else(|| EncodingError::MissingColumn("max_price", 16))?;
    let min_price_values = cols
        .get(17)
        .ok_or_else(|| EncodingError::MissingColumn("min_price", 17))?;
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
        let base_currency = super::decode_currency(
            base_currency_values.value(i),
            "base_currency",
            "tokenized_asset.base_currency",
            i,
        )?;
        let quote_currency = super::decode_currency(
            quote_currency_values.value(i),
            "quote_currency",
            "tokenized_asset.quote_currency",
            i,
        )?;

        let isin = optional_str_value(Some(isin_values), "isin", i)?.map(Ustr::from);

        let price_prec = price_precision_values.value(i);
        let size_prec = size_precision_values.value(i);

        let price_increment = Price::from_str(price_increment_values.value(i))
            .map_err(|e| EncodingError::ParseError("price_increment", format!("row {i}: {e}")))?;
        let size_increment = Quantity::from_str(size_increment_values.value(i))
            .map_err(|e| EncodingError::ParseError("size_increment", format!("row {i}: {e}")))?;
        let multiplier = Quantity::from_str(multiplier_values.value(i))
            .map_err(|e| EncodingError::ParseError("multiplier", format!("row {i}: {e}")))?;

        let lot_size = optional_parsed_value(Some(lot_size_values), "lot_size", i)?;

        let max_quantity = optional_parsed_value(Some(max_quantity_values), "max_quantity", i)?;

        let min_quantity = optional_parsed_value(Some(min_quantity_values), "min_quantity", i)?;

        let max_notional = optional_money_value(Some(max_notional_values), "max_notional", i)?;

        let min_notional = optional_money_value(Some(min_notional_values), "min_notional", i)?;

        let max_price = optional_parsed_value(Some(max_price_values), "max_price", i)?;

        let min_price = optional_parsed_value(Some(min_price_values), "min_price", i)?;

        let margin_init = Decimal::from_str(margin_init_values.value(i))
            .map_err(|e| EncodingError::ParseError("margin_init", format!("row {i}: {e}")))?;
        let margin_maint = Decimal::from_str(margin_maint_values.value(i))
            .map_err(|e| EncodingError::ParseError("margin_maint", format!("row {i}: {e}")))?;

        let info = decode_info(info_values, i)?;

        let ts_event = nautilus_core::UnixNanos::from(ts_event_values.value(i));
        let ts_init = nautilus_core::UnixNanos::from(ts_init_values.value(i));

        let tick_scheme = optional_ustr_value(tick_scheme_values, i);

        let tokenized_asset = TokenizedAsset::builder()
            .instrument_id(id)
            .raw_symbol(raw_symbol)
            .asset_class(asset_class)
            .base_currency(base_currency)
            .quote_currency(quote_currency)
            .maybe_isin(isin)
            .price_precision(price_prec)
            .size_precision(size_prec)
            .price_increment(price_increment)
            .size_increment(size_increment)
            .multiplier(multiplier)
            .maybe_lot_size(lot_size)
            .maybe_max_quantity(max_quantity)
            .maybe_min_quantity(min_quantity)
            .maybe_max_notional(max_notional)
            .maybe_min_notional(min_notional)
            .maybe_max_price(max_price)
            .maybe_min_price(min_price)
            .margin_init(margin_init)
            .margin_maint(margin_maint)
            .maybe_tick_scheme(tick_scheme)
            .maybe_info(info)
            .ts_event(ts_event)
            .ts_init(ts_init)
            .build()
            .map_err(|e| super::instrument_validation_error::<TokenizedAsset>(i, e))?;

        result.push(tokenized_asset);
    }

    Ok(result)
}
