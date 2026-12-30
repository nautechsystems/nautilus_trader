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

use std::{
    env,
    marker::PhantomData,
    path::{Path, PathBuf},
};

use ahash::AHashMap;
use anyhow::Context;
use databento::dbn::{self, InstrumentDefMsg, InstrumentDefRec};
use dbn::{
    Publisher,
    decode::{DbnMetadata, DecodeRecordRef, dbn::Decoder},
};
use indexmap::IndexMap;
use nautilus_model::{
    data::{Bar, Data, InstrumentStatus, OrderBookDelta, OrderBookDepth, QuoteTick, TradeTick},
    identifiers::{InstrumentId, Symbol, Venue, futures::FuturesYearDigits},
    instruments::{Instrument, InstrumentAny},
};

use super::{
    decode::{
        MboDeltaBuffer, decode_imbalance_msg, decode_mbo_msg, decode_record, decode_statistics_msg,
        decode_status_msg, is_supported_stat_type,
    },
    symbology::{decode_nautilus_instrument_id, nautilus_symbol, resolve_futures_instrument_id},
    types::{DatabentoImbalance, DatabentoPublisher, DatabentoStatistics, Dataset, PublisherId},
};
use crate::{
    common::{build_publisher_venue_map, load_publishers},
    decode::{
        DatabentoDecodeConfig, decode_instrument_def_msg, skip_glbx_outright_without_multiplier,
    },
    symbology::MetadataCache,
};

/// A Nautilus data loader for Databento Binary Encoding (DBN) format data.
///
/// # Supported Schemas
///  - `MBO` -> `OrderBookDelta`
///  - `MBP_1` -> `(QuoteTick, Option<TradeTick>)`
///  - `MBP_10` -> `OrderBookDepth`
///  - `BBO_1S` -> `QuoteTick`
///  - `BBO_1M` -> `QuoteTick`
///  - `CMBP_1` -> `(QuoteTick, Option<TradeTick>)`
///  - `CBBO_1S` -> `QuoteTick`
///  - `CBBO_1M` -> `QuoteTick`
///  - `TCBBO` -> `(QuoteTick, TradeTick)`
///  - `TBBO` -> `(QuoteTick, TradeTick)`
///  - `TRADES` -> `TradeTick`
///  - `OHLCV_1S` -> `Bar`
///  - `OHLCV_1M` -> `Bar`
///  - `OHLCV_1H` -> `Bar`
///  - `OHLCV_1D` -> `Bar`
///  - `OHLCV_EOD` -> `Bar`
///  - `DEFINITION` -> `Instrument`
///  - `IMBALANCE` -> `DatabentoImbalance`
///  - `STATISTICS` -> `DatabentoStatistics`
///  - `STATUS` -> `InstrumentStatus`
///
/// # References
///
/// <https://databento.com/docs/schemas-and-data-formats>
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.databento")
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.databento")
)]
#[derive(Debug)]
pub struct DatabentoDataLoader {
    futures_year_digits: FuturesYearDigits,
    share_class_space: bool,
    publishers_map: IndexMap<PublisherId, DatabentoPublisher>,
    venue_dataset_map: IndexMap<Venue, Dataset>,
    publisher_venue_map: IndexMap<PublisherId, Venue>,
    symbol_venue_map: AHashMap<Symbol, Venue>,
    price_precisions: AHashMap<Symbol, u8>,
    futures_symbols: AHashMap<(PublisherId, u32, time::Date), Symbol>,
}

impl DatabentoDataLoader {
    /// Creates a new [`DatabentoDataLoader`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if locating or loading publishers data fails.
    pub fn new(publishers_filepath: Option<PathBuf>) -> anyhow::Result<Self> {
        let mut loader = Self {
            futures_year_digits: FuturesYearDigits::default(),
            share_class_space: true,
            publishers_map: IndexMap::new(),
            venue_dataset_map: IndexMap::new(),
            publisher_venue_map: IndexMap::new(),
            symbol_venue_map: AHashMap::new(),
            price_precisions: AHashMap::new(),
            futures_symbols: AHashMap::new(),
        };

        // Load publishers
        let publishers_filepath = if let Some(p) = publishers_filepath {
            p
        } else {
            // Use built-in publishers path
            let mut exe_path = env::current_exe()?;
            exe_path.pop();
            exe_path.push("publishers.json");
            exe_path
        };

        loader
            .load_publishers(publishers_filepath)
            .context("error loading publishers.json")?;

        Ok(loader)
    }

    /// Selects one- or two-digit years for futures instrument IDs.
    #[must_use]
    pub fn with_futures_year_digits(mut self, futures_year_digits: FuturesYearDigits) -> Self {
        self.futures_year_digits = futures_year_digits;
        self
    }

    /// Spells a share class with a space in instrument IDs (`BRK.B` -> `BRK B`).
    #[must_use]
    pub fn with_share_class_space(mut self, share_class_space: bool) -> Self {
        self.share_class_space = share_class_space;
        self
    }

    /// Load the publishers data from the file at the given `filepath`.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or parsed as JSON.
    pub fn load_publishers(&mut self, filepath: PathBuf) -> anyhow::Result<()> {
        let publishers = load_publishers(filepath)?;

        self.publishers_map = publishers
            .iter()
            .cloned()
            .map(|p| (p.publisher_id, p))
            .collect();

        let mut venue_dataset_map = IndexMap::new();

        // Only insert a dataset if the venue key is not already in the map
        for publisher in &publishers {
            let venue = Venue::from(publisher.venue.as_str());
            let dataset = Dataset::from(publisher.dataset.as_str());
            venue_dataset_map.entry(venue).or_insert(dataset);
        }

        self.venue_dataset_map = venue_dataset_map;
        apply_default_venue_dataset_mappings(&mut self.venue_dataset_map);

        self.publisher_venue_map = build_publisher_venue_map(&publishers);

        Ok(())
    }

    /// Returns the internal Databento publishers currently held by the loader.
    #[must_use]
    pub const fn get_publishers(&self) -> &IndexMap<u16, DatabentoPublisher> {
        &self.publishers_map
    }

    /// Sets the `venue` to map to the given `dataset`.
    pub fn set_dataset_for_venue(&mut self, dataset: Dataset, venue: Venue) {
        _ = self.venue_dataset_map.insert(venue, dataset);
    }

    /// Returns the dataset which matches the given `venue` (if found).
    #[must_use]
    pub fn get_dataset_for_venue(&self, venue: &Venue) -> Option<&Dataset> {
        self.venue_dataset_map.get(venue)
    }

    /// Returns the venue which matches the given `publisher_id` (if found).
    #[must_use]
    pub fn get_venue_for_publisher(&self, publisher_id: PublisherId) -> Option<&Venue> {
        self.publisher_venue_map.get(&publisher_id)
    }

    /// Caches a `price_precision` for the given `symbol`.
    ///
    /// When market data is read without an explicit `price_precision` argument,
    /// the loader resolves precision per record from this cache. Definitions
    /// loaded via [`Self::load_instruments`] are inserted automatically.
    pub fn set_price_precision(&mut self, symbol: Symbol, price_precision: u8) {
        self.price_precisions.insert(symbol, price_precision);
    }

    /// Returns the cached price precisions keyed by symbol.
    #[must_use]
    pub const fn get_price_precisions(&self) -> &AHashMap<Symbol, u8> {
        &self.price_precisions
    }

    /// Resolves a price precision for the given `instrument_id`.
    ///
    /// Resolution order:
    /// 1. The explicit `price_precision` argument (if `Some`).
    /// 2. The cached precision for the instrument's symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if no precision is available.
    fn resolve_price_precision(
        &self,
        instrument_id: &InstrumentId,
        price_precision: Option<u8>,
    ) -> anyhow::Result<u8> {
        if let Some(precision) = price_precision {
            return Ok(precision);
        }

        self.price_precisions
            .get(&instrument_id.symbol)
            .copied()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Could not resolve `price_precision` for {instrument_id}: \
                     pass `price_precision` explicitly, call `set_price_precision`, \
                     or load the instrument definitions first via `load_instruments`"
                )
            })
    }

    /// Returns the schema for the given `filepath`.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be decoded or metadata retrieval fails.
    pub fn schema_from_file(&self, filepath: &Path) -> anyhow::Result<Option<String>> {
        let decoder = Decoder::from_zstd_file(filepath)?;
        let metadata = decoder.metadata();
        Ok(metadata.schema.map(|schema| schema.to_string()))
    }

    /// Reads instrument definition records from a DBN file.
    ///
    /// # Errors
    ///
    /// Returns an error if decoding the definition records fails.
    pub fn read_definition_records<'a>(
        &'a mut self,
        filepath: &Path,
        use_exchange_as_venue: bool,
        decode_config: Option<&'a DatabentoDecodeConfig>,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<InstrumentAny>> + 'a> {
        let decoder = Decoder::from_zstd_file(filepath)?;
        let mut stream = RecordStream::<_, InstrumentDefMsg>::new(decoder);

        Ok(std::iter::from_fn(move || {
            loop {
                let record = match stream.next_record() {
                    Ok(record) => record?,
                    Err(e) => return Some(Err(anyhow::anyhow!("Stream advance error: {e}"))),
                };
                let Some(msg) = record.get::<InstrumentDefMsg>() else {
                    return Some(Err(anyhow::anyhow!("Failed to decode InstrumentDefMsg")));
                };

                if skip_glbx_outright_without_multiplier(msg) {
                    continue;
                }

                let result: anyhow::Result<Option<InstrumentAny>> = (|| {
                    let raw_symbol = msg
                        .raw_symbol()
                        .map_err(|e| anyhow::anyhow!("Error decoding `raw_symbol`: {e}"))?;
                    let symbol = nautilus_symbol(raw_symbol, self.share_class_space);

                    let publisher = msg
                        .hd
                        .publisher()
                        .map_err(|e| anyhow::anyhow!("Invalid `publisher` for record: {e}"))?;
                    let venue = match publisher {
                        Publisher::GlbxMdp3Glbx if use_exchange_as_venue => {
                            let exchange = msg.exchange().map_err(|e| {
                                anyhow::anyhow!("Missing `exchange` for record: {e}")
                            })?;
                            let venue = Venue::from_code(exchange).map_err(|e| {
                                anyhow::anyhow!("Venue not found for exchange {exchange}: {e}")
                            })?;
                            self.symbol_venue_map.insert(symbol, venue);
                            venue
                        }
                        _ => *self
                            .publisher_venue_map
                            .get(&msg.hd.publisher_id)
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "Venue not found for publisher_id {}",
                                    msg.hd.publisher_id
                                )
                            })?,
                    };
                    let instrument_id = InstrumentId::new(symbol, venue);
                    let instrument_id = resolve_futures_instrument_id(
                        &record,
                        instrument_id,
                        self.futures_year_digits,
                        &self.symbol_venue_map,
                        None,
                    )?;
                    self.symbol_venue_map.insert(instrument_id.symbol, venue);
                    let ts_init = msg.ts_recv.into();

                    let instrument = decode_instrument_def_msg(
                        msg,
                        instrument_id,
                        Some(ts_init),
                        decode_config,
                    )?;

                    if instrument.is_some() && instrument_id.symbol != symbol {
                        let date = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(
                            msg.ts_recv,
                        ))?
                        .date();
                        self.futures_symbols.insert(
                            (msg.hd.publisher_id, msg.hd.instrument_id, date),
                            instrument_id.symbol,
                        );
                    }

                    Ok(instrument)
                })();

                match result {
                    Ok(Some(item)) => return Some(Ok(item)),
                    Ok(None) => {}
                    Err(e) => return Some(Err(e)),
                }
            }
        }))
    }

    /// Reads and decodes market data records from a DBN file.
    ///
    /// # Errors
    ///
    /// Returns an error if reading records fails.
    pub fn read_records<T>(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
        include_trades: bool,
        bars_timestamp_on_close: Option<bool>,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<(Option<Data>, Option<Data>)>> + '_>
    where
        T: dbn::v3::HasRType + 'static,
    {
        let decoder = Decoder::from_zstd_file(filepath)?;
        let mut metadata_cache = if instrument_id.is_none() {
            Some(MetadataCache::new(decoder.metadata().clone()))
        } else {
            None
        };
        let mut stream = RecordStream::<_, T>::new(decoder);
        let fixed_instrument_id = instrument_id.is_some();
        let mut fixed_price_precision = price_precision;

        Ok(std::iter::from_fn(move || {
            let result: anyhow::Result<Option<(Option<Data>, Option<Data>)>> = (|| {
                let record = stream
                    .next_record()
                    .map_err(|e| anyhow::anyhow!("Stream advance error: {e}"))?;

                if let Some(record) = record {
                    let instrument_id = self
                        .resolve_record_instrument_id(&record, instrument_id, &mut metadata_cache)
                        .context("failed to decode instrument id")?;
                    let resolved_precision = self.resolve_stream_price_precision(
                        &instrument_id,
                        fixed_instrument_id,
                        &mut fixed_price_precision,
                    )?;
                    let (item1, item2) = decode_record(
                        &record,
                        instrument_id,
                        resolved_precision,
                        None,
                        include_trades,
                        bars_timestamp_on_close.unwrap_or(true),
                    )?;
                    Ok(Some((item1, item2)))
                } else {
                    Ok(None)
                }
            })();

            match result {
                Ok(Some(v)) => Some(Ok(v)),
                Ok(None) => None,
                Err(e) => Some(Err(e)),
            }
        }))
    }

    /// Loads all instrument definitions from a DBN file.
    ///
    /// When `skip_on_error` is true, instruments that fail to decode are logged
    /// as warnings and skipped. When false (default), any decode error is propagated.
    ///
    /// # Errors
    ///
    /// Returns an error if loading instruments fails.
    pub fn load_instruments(
        &mut self,
        filepath: &Path,
        use_exchange_as_venue: bool,
        skip_on_error: bool,
        decode_config: Option<&DatabentoDecodeConfig>,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        let instruments = if skip_on_error {
            let mut collected = Vec::new();

            for result in
                self.read_definition_records(filepath, use_exchange_as_venue, decode_config)?
            {
                match result {
                    Ok(instrument) => collected.push(instrument),
                    Err(e) => log::warn!("Skipping instrument: {e}"),
                }
            }
            collected
        } else {
            self.read_definition_records(filepath, use_exchange_as_venue, decode_config)?
                .collect::<Result<Vec<_>, _>>()?
        };

        for instrument in &instruments {
            self.price_precisions
                .insert(instrument.id().symbol, instrument.price_precision());
        }

        Ok(instruments)
    }

    /// Loads order book delta messages from a DBN MBO schema file.
    ///
    /// Cannot include trades.
    ///
    /// # Errors
    ///
    /// Returns an error if loading order book deltas fails.
    pub fn load_order_book_deltas(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<Vec<OrderBookDelta>> {
        self.read_order_book_deltas(filepath, instrument_id, price_precision)?
            .collect()
    }

    /// Reads order book delta messages from a DBN MBO schema file without collecting them.
    ///
    /// Cannot include trades.
    ///
    /// # Errors
    ///
    /// Returns an error if opening or decoding order book deltas fails.
    pub fn read_order_book_deltas(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<OrderBookDelta>> + '_> {
        let decoder = Decoder::from_zstd_file(filepath)?;
        let mut metadata_cache = if instrument_id.is_none() {
            Some(MetadataCache::new(decoder.metadata().clone()))
        } else {
            None
        };
        let mut stream = RecordStream::<_, dbn::MboMsg>::new(decoder);
        let fixed_instrument_id = instrument_id.is_some();
        let mut fixed_price_precision = price_precision;
        let mut delta_buffer = MboDeltaBuffer::default();
        let mut terminal_error = None;
        let mut finished = false;

        Ok(std::iter::from_fn(move || {
            loop {
                if let Some(delta) = delta_buffer.pop_ready() {
                    return Some(Ok(delta));
                }

                if finished {
                    return terminal_error.take().map(Err);
                }

                let result: anyhow::Result<bool> = (|| {
                    let record = stream
                        .next_record()
                        .map_err(|e| anyhow::anyhow!("Stream advance error: {e}"))?;

                    let Some(record) = record else {
                        return Ok(false);
                    };
                    let instrument_id = self
                        .resolve_record_instrument_id(&record, instrument_id, &mut metadata_cache)
                        .context("failed to decode instrument id")?;
                    let resolved_precision = self.resolve_stream_price_precision(
                        &instrument_id,
                        fixed_instrument_id,
                        &mut fixed_price_precision,
                    )?;
                    let msg = record
                        .get::<dbn::MboMsg>()
                        .ok_or_else(|| anyhow::anyhow!("Failed to decode MboMsg"))?;
                    let (delta, _trade) =
                        decode_mbo_msg(msg, instrument_id, resolved_precision, None, false)?;
                    delta_buffer.push(msg, instrument_id, delta);
                    Ok(true)
                })();

                match result {
                    Ok(true) => {}
                    Ok(false) => {
                        delta_buffer.finish();
                        finished = true;
                    }
                    Err(e) => {
                        delta_buffer.finish();
                        terminal_error = Some(e);
                        finished = true;
                    }
                }
            }
        }))
    }

    /// Loads order book depth snapshots from a DBN MBP-10 schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if loading order book depth fails.
    pub fn load_order_book_depth(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<Vec<OrderBookDepth>> {
        self.read_records::<dbn::Mbp10Msg>(filepath, instrument_id, price_precision, false, None)?
            .filter_map(|result| match result {
                Ok((Some(item1), _)) => {
                    if let Data::BookDepth(depth) = item1 {
                        Some(Ok(*depth))
                    } else {
                        None
                    }
                }
                Ok((None, _)) => None,
                Err(e) => Some(Err(e)),
            })
            .collect()
    }

    /// Loads quote tick messages from a DBN MBP-1 or TBBO schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if loading quotes fails.
    pub fn load_quotes(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<Vec<QuoteTick>> {
        self.read_records::<dbn::Mbp1Msg>(filepath, instrument_id, price_precision, false, None)?
            .filter_map(|result| match result {
                Ok((Some(item1), _)) => {
                    if let Data::Quote(quote) = item1 {
                        Some(Ok(quote))
                    } else {
                        None
                    }
                }
                Ok((None, _)) => None,
                Err(e) => Some(Err(e)),
            })
            .collect()
    }

    /// Loads best bid/offer quote messages from a DBN BBO schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if loading BBO quotes fails.
    pub fn load_bbo_quotes(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<Vec<QuoteTick>> {
        self.read_records::<dbn::BboMsg>(filepath, instrument_id, price_precision, false, None)?
            .filter_map(|result| match result {
                Ok((Some(item1), _)) => {
                    if let Data::Quote(quote) = item1 {
                        Some(Ok(quote))
                    } else {
                        None
                    }
                }
                Ok((None, _)) => None,
                Err(e) => Some(Err(e)),
            })
            .collect()
    }

    /// Loads consolidated MBP-1 quote messages from a DBN CMBP-1 schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if loading consolidated MBP-1 quotes fails.
    pub fn load_cmbp_quotes(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<Vec<QuoteTick>> {
        self.read_records::<dbn::Cmbp1Msg>(filepath, instrument_id, price_precision, false, None)?
            .filter_map(|result| match result {
                Ok((Some(item1), _)) => {
                    if let Data::Quote(quote) = item1 {
                        Some(Ok(quote))
                    } else {
                        None
                    }
                }
                Ok((None, _)) => None,
                Err(e) => Some(Err(e)),
            })
            .collect()
    }

    /// Loads consolidated best bid/offer quote messages from a DBN CBBO schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if loading consolidated BBO quotes fails.
    pub fn load_cbbo_quotes(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<Vec<QuoteTick>> {
        self.read_records::<dbn::CbboMsg>(filepath, instrument_id, price_precision, false, None)?
            .filter_map(|result| match result {
                Ok((Some(item1), _)) => {
                    if let Data::Quote(quote) = item1 {
                        Some(Ok(quote))
                    } else {
                        None
                    }
                }
                Ok((None, _)) => None,
                Err(e) => Some(Err(e)),
            })
            .collect()
    }

    /// Loads trade messages from a DBN TBBO schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if loading TBBO trades fails.
    pub fn load_tbbo_trades(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<Vec<TradeTick>> {
        self.read_records::<dbn::TbboMsg>(filepath, instrument_id, price_precision, true, None)?
            .filter_map(|result| match result {
                Ok((_, maybe_item2)) => {
                    if let Some(Data::Trade(trade)) = maybe_item2 {
                        Some(Ok(trade))
                    } else {
                        None
                    }
                }
                Err(e) => Some(Err(e)),
            })
            .collect()
    }

    /// Loads trade messages from a DBN TCBBO schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if loading TCBBO trades fails.
    pub fn load_tcbbo_trades(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<Vec<TradeTick>> {
        self.read_records::<dbn::TcbboMsg>(filepath, instrument_id, price_precision, true, None)?
            .filter_map(|result| match result {
                Ok((_, maybe_item2)) => {
                    if let Some(Data::Trade(trade)) = maybe_item2 {
                        Some(Ok(trade))
                    } else {
                        None
                    }
                }
                Err(e) => Some(Err(e)),
            })
            .collect()
    }

    /// Loads trade messages from a DBN TRADES schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if loading trades fails.
    pub fn load_trades(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<Vec<TradeTick>> {
        self.read_records::<dbn::TradeMsg>(filepath, instrument_id, price_precision, false, None)?
            .filter_map(|result| match result {
                Ok((Some(item1), _)) => {
                    if let Data::Trade(trade) = item1 {
                        Some(Ok(trade))
                    } else {
                        None
                    }
                }
                Ok((None, _)) => None,
                Err(e) => Some(Err(e)),
            })
            .collect()
    }

    /// Loads OHLCV bar messages from a DBN OHLCV schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if loading bars fails.
    pub fn load_bars(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
        timestamp_on_close: Option<bool>,
    ) -> anyhow::Result<Vec<Bar>> {
        self.read_records::<dbn::OhlcvMsg>(
            filepath,
            instrument_id,
            price_precision,
            false,
            timestamp_on_close,
        )?
        .filter_map(|result| match result {
            Ok((Some(item1), _)) => {
                if let Data::Bar(bar) = item1 {
                    Some(Ok(bar))
                } else {
                    None
                }
            }
            Ok((None, _)) => None,
            Err(e) => Some(Err(e)),
        })
        .collect()
    }

    /// Loads instrument status messages from a DBN STATUS schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if loading status records fails.
    pub fn load_status_records<T>(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<InstrumentStatus>> + '_>
    where
        T: dbn::v3::HasRType + 'static,
    {
        let decoder = Decoder::from_zstd_file(filepath)?;
        let mut metadata_cache = if instrument_id.is_none() {
            Some(MetadataCache::new(decoder.metadata().clone()))
        } else {
            None
        };
        let mut stream = RecordStream::<_, T>::new(decoder);

        Ok(std::iter::from_fn(move || {
            let record = match stream.next_record() {
                Ok(record) => record,
                Err(e) => return Some(Err(e.into())),
            };

            match record {
                Some(record) => {
                    let instrument_id = match self.resolve_record_instrument_id(
                        &record,
                        instrument_id,
                        &mut metadata_cache,
                    ) {
                        Ok(id) => id,
                        Err(e) => return Some(Err(e)),
                    };

                    let msg = match record.get::<dbn::StatusMsg>() {
                        Some(m) => m,
                        None => return Some(Err(anyhow::anyhow!("Invalid `StatusMsg`"))),
                    };
                    let ts_init = msg.ts_recv.into();

                    match decode_status_msg(msg, instrument_id, Some(ts_init)) {
                        Ok(data) => Some(Ok(data)),
                        Err(e) => Some(Err(e)),
                    }
                }
                None => None,
            }
        }))
    }

    /// Reads imbalance messages from a DBN IMBALANCE schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if reading imbalance records fails.
    pub fn read_imbalance_records<T>(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<DatabentoImbalance>> + '_>
    where
        T: dbn::v3::HasRType + 'static,
    {
        let decoder = Decoder::from_zstd_file(filepath)?;
        let mut metadata_cache = if instrument_id.is_none() {
            Some(MetadataCache::new(decoder.metadata().clone()))
        } else {
            None
        };
        let mut stream = RecordStream::<_, T>::new(decoder);
        let fixed_instrument_id = instrument_id.is_some();
        let mut fixed_price_precision = price_precision;

        Ok(std::iter::from_fn(move || {
            let record = match stream.next_record() {
                Ok(record) => record,
                Err(e) => return Some(Err(e.into())),
            };

            match record {
                Some(record) => {
                    let instrument_id = match self.resolve_record_instrument_id(
                        &record,
                        instrument_id,
                        &mut metadata_cache,
                    ) {
                        Ok(id) => id,
                        Err(e) => return Some(Err(e)),
                    };
                    let resolved_precision = match self.resolve_stream_price_precision(
                        &instrument_id,
                        fixed_instrument_id,
                        &mut fixed_price_precision,
                    ) {
                        Ok(p) => p,
                        Err(e) => return Some(Err(e)),
                    };

                    let msg = match record.get::<dbn::ImbalanceMsg>() {
                        Some(m) => m,
                        None => return Some(Err(anyhow::anyhow!("Invalid `ImbalanceMsg`"))),
                    };
                    let ts_init = msg.ts_recv.into();

                    match decode_imbalance_msg(
                        msg,
                        instrument_id,
                        resolved_precision,
                        Some(ts_init),
                    ) {
                        Ok(data) => Some(Ok(data)),
                        Err(e) => Some(Err(e)),
                    }
                }
                None => None,
            }
        }))
    }

    /// Reads statistics messages from a DBN STATISTICS schema file.
    ///
    /// # Errors
    ///
    /// Returns an error if reading statistics records fails.
    pub fn read_statistics_records<T>(
        &self,
        filepath: &Path,
        instrument_id: Option<InstrumentId>,
        price_precision: Option<u8>,
    ) -> anyhow::Result<impl Iterator<Item = anyhow::Result<DatabentoStatistics>> + '_>
    where
        T: dbn::v3::HasRType + 'static,
    {
        let decoder = Decoder::from_zstd_file(filepath)?;
        let mut metadata_cache = if instrument_id.is_none() {
            Some(MetadataCache::new(decoder.metadata().clone()))
        } else {
            None
        };
        let mut stream = RecordStream::<_, T>::new(decoder);
        let fixed_instrument_id = instrument_id.is_some();
        let mut fixed_price_precision = price_precision;

        // Loop over skipped records so one unsupported stat_type does not terminate
        // the stream; precheck before precision resolution.
        Ok(std::iter::from_fn(move || {
            loop {
                let record = match stream.next_record() {
                    Ok(record) => record?,
                    Err(e) => return Some(Err(e.into())),
                };
                let msg = match record.get::<dbn::StatMsg>() {
                    Some(m) => m,
                    None => return Some(Err(anyhow::anyhow!("Invalid `StatMsg`"))),
                };

                if !is_supported_stat_type(msg.stat_type) {
                    log::warn!("Skipping unsupported `stat_type` {}", msg.stat_type);
                    continue;
                }

                let instrument_id = match self.resolve_record_instrument_id(
                    &record,
                    instrument_id,
                    &mut metadata_cache,
                ) {
                    Ok(id) => id,
                    Err(e) => return Some(Err(e)),
                };
                let resolved_precision = match self.resolve_stream_price_precision(
                    &instrument_id,
                    fixed_instrument_id,
                    &mut fixed_price_precision,
                ) {
                    Ok(p) => p,
                    Err(e) => return Some(Err(e)),
                };
                let ts_init = msg.ts_recv.into();

                match decode_statistics_msg(msg, instrument_id, resolved_precision, Some(ts_init)) {
                    Ok(Some(data)) => return Some(Ok(data)),
                    Ok(None) => {}
                    Err(e) => return Some(Err(e)),
                }
            }
        }))
    }

    fn resolve_record_instrument_id(
        &self,
        record: &dbn::RecordRef,
        instrument_id: Option<InstrumentId>,
        metadata_cache: &mut Option<MetadataCache>,
    ) -> anyhow::Result<InstrumentId> {
        if let Some(instrument_id) = instrument_id {
            return Ok(instrument_id);
        }

        let metadata_cache = metadata_cache
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("missing metadata cache for dynamic instrument id"))?;

        decode_nautilus_instrument_id(
            record,
            metadata_cache,
            &self.publisher_venue_map,
            &self.symbol_venue_map,
            self.futures_year_digits,
            self.share_class_space,
            &self.futures_symbols,
            None,
        )
    }

    fn resolve_stream_price_precision(
        &self,
        instrument_id: &InstrumentId,
        fixed_instrument_id: bool,
        fixed_price_precision: &mut Option<u8>,
    ) -> anyhow::Result<u8> {
        if let Some(precision) = *fixed_price_precision {
            return Ok(precision);
        }

        let precision = self.resolve_price_precision(instrument_id, None)?;
        if fixed_instrument_id {
            *fixed_price_precision = Some(precision);
        }

        Ok(precision)
    }
}

/// Applies default venue-to-dataset mappings for consolidated Databento feeds.
/// GLBX.MDP3 covers CME Globex exchange MICs; OPRA.PILLAR covers OPRA option venues;
/// EQUS.MINI is the consolidated US equities default.
fn apply_default_venue_dataset_mappings(venue_dataset_map: &mut IndexMap<Venue, Dataset>) {
    let glbx = Dataset::from("GLBX.MDP3");

    for venue in [
        Venue::CBCM(),
        Venue::GLBX(),
        Venue::NYUM(),
        Venue::XCBT(),
        Venue::XCEC(),
        Venue::XCME(),
        Venue::XFXS(),
        Venue::XNYM(),
    ] {
        _ = venue_dataset_map.insert(venue, glbx);
    }

    // publishers.json seeds the consolidated EQUS venue with the unreleased EQUS.PLUS,
    // so pin it to EQUS.MINI, the cheapest released US equities feed.
    _ = venue_dataset_map.insert(Venue::from("EQUS"), Dataset::from("EQUS.MINI"));

    let opra = Dataset::from("OPRA.PILLAR");
    for venue_code in [
        "AMXO", "XBOX", "XCBO", "EMLD", "EDGO", "GMNI", "XISX", "MCRY", "XMIO", "ARCO", "OPRA",
        "MPRL", "XNDQ", "XBXO", "C2OX", "XPHL", "BATO", "MXOP", "SPHR",
    ] {
        _ = venue_dataset_map.insert(Venue::from(venue_code), opra);
    }
}

// Yields the decoder's own record references, which keep the `ts_out` suffix that a typed record
// omits. Ends after the first error.
struct RecordStream<D, T> {
    decoder: D,
    finished: bool,
    record_type: PhantomData<T>,
}

impl<D, T> RecordStream<D, T>
where
    D: DecodeRecordRef,
    T: dbn::v3::HasRType,
{
    fn new(decoder: D) -> Self {
        Self {
            decoder,
            finished: false,
            record_type: PhantomData,
        }
    }

    fn next_record(&mut self) -> dbn::Result<Option<dbn::RecordRef<'_>>> {
        if self.finished {
            return Ok(None);
        }

        // Set until a record of type `T` decodes, so an error or end of input stays terminal
        self.finished = true;

        let Some(record) = self.decoder.decode_record_ref()? else {
            return Ok(None);
        };
        record.try_get::<T>()?;
        self.finished = false;

        Ok(Some(record))
    }
}
