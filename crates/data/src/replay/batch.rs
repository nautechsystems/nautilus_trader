// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  you may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Typed and compatibility batch storage for historical replay.

use nautilus_core::UnixNanos;
use nautilus_model::data::{BatchView, Data, DataBatch, DataRef, OrderBookDeltas};

macro_rules! collect_batch {
    ($data:expr, $data_variant:ident, $batch_variant:ident) => {
        ReplayBatch::Typed(DataBatch::$batch_variant(BatchView::from(
            $data
                .into_iter()
                .map(|item| match item {
                    Data::$data_variant(value) => value,
                    _ => unreachable!("data kind changed during batch conversion"),
                })
                .collect::<Vec<_>>(),
        )))
    };
    ($data:expr, $data_variant:ident, $batch_variant:ident, boxed) => {
        ReplayBatch::Typed(DataBatch::$batch_variant(BatchView::from(
            $data
                .into_iter()
                .map(|item| match item {
                    Data::$data_variant(value) => *value,
                    _ => unreachable!("data kind changed during batch conversion"),
                })
                .collect::<Vec<_>>(),
        )))
    };
}

/// One batch of typed rows, original mixed or custom rows, or an assembled book event.
#[derive(Debug)]
pub enum ReplayBatch {
    /// Original mixed or custom rows, with logical offsets preserved.
    Compatibility(BatchView<Data>),
    /// Homogeneous typed rows.
    Typed(DataBatch),
    /// One assembled book event, retaining its original allocation.
    BookDeltas {
        /// The completed event, moved out by owned consumption.
        data: Option<Box<OrderBookDeltas>>,
        /// The consumed event's timestamp, retained for refill validation.
        ts_consumed: Option<UnixNanos>,
    },
}

impl ReplayBatch {
    /// Retains a completed book event for transfer without cloning its deltas.
    pub fn from_book_deltas(data: Box<OrderBookDeltas>) -> Self {
        Self::BookDeltas {
            data: Some(data),
            ts_consumed: None,
        }
    }

    pub(crate) fn from_data(data: Vec<Data>) -> Self {
        let Some(first) = data.first() else {
            return Self::Compatibility(BatchView::from(data));
        };
        let kind = DataKind::from(first);
        if data.iter().any(|item| DataKind::from(item) != kind) {
            return Self::Compatibility(BatchView::from(data));
        }

        match kind {
            DataKind::Instrument => collect_batch!(data, Instrument, Instrument, boxed),
            DataKind::BookDelta => collect_batch!(data, BookDelta, BookDelta),
            DataKind::BookDeltas => collect_batch!(data, BookDeltas, BookDeltas, boxed),
            DataKind::BookDepth => collect_batch!(data, BookDepth, BookDepth, boxed),
            DataKind::Quote => collect_batch!(data, Quote, Quote),
            DataKind::Trade => collect_batch!(data, Trade, Trade),
            DataKind::Bar => collect_batch!(data, Bar, Bar),
            DataKind::MarkPrice => collect_batch!(data, MarkPrice, MarkPrice),
            DataKind::IndexPrice => collect_batch!(data, IndexPrice, IndexPrice),
            DataKind::FundingRate => collect_batch!(data, FundingRate, FundingRate),
            DataKind::OptionGreeks => collect_batch!(data, OptionGreeks, OptionGreeks),
            DataKind::InstrumentStatus => {
                collect_batch!(data, InstrumentStatus, InstrumentStatus)
            }
            DataKind::InstrumentClose => {
                collect_batch!(data, InstrumentClose, InstrumentClose)
            }
            DataKind::Custom => Self::Compatibility(BatchView::from(data)),
            #[cfg(feature = "defi")]
            DataKind::Defi => collect_batch!(data, Defi, Defi, boxed),
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Compatibility(data) => data.len(),
            Self::Typed(data) => data.len(),
            Self::BookDeltas { data, .. } => usize::from(data.is_some()),
        }
    }

    // Keeps borrowed replay dispatch inlinable across the crate boundary
    #[inline]
    pub(crate) fn get(&self, index: usize) -> Option<DataRef<'_>> {
        match self {
            Self::Compatibility(data) => data.get(index).map(DataRef::from),
            Self::Typed(data) => data.get(index),
            Self::BookDeltas { data, .. } => {
                if index == 0 {
                    data.as_deref().map(DataRef::BookDeltas)
                } else {
                    None
                }
            }
        }
    }

    pub(crate) fn take_owned(&mut self, index: usize) -> Option<Data> {
        if let Self::BookDeltas { data, ts_consumed } = self {
            if index != 0 {
                return None;
            }

            let deltas = data.take()?;
            *ts_consumed = Some(deltas.ts_init);
            return Some(Data::BookDeltas(deltas));
        }

        self.get_owned(index)
    }

    pub(crate) fn ts_consumed(&self) -> Option<UnixNanos> {
        match self {
            Self::BookDeltas {
                data: None,
                ts_consumed,
            } => *ts_consumed,
            _ => None,
        }
    }

    pub(crate) fn get_owned(&self, index: usize) -> Option<Data> {
        self.get(index).map(|data| data.to_owned_data())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DataKind {
    Instrument,
    BookDelta,
    BookDeltas,
    BookDepth,
    Quote,
    Trade,
    Bar,
    MarkPrice,
    IndexPrice,
    FundingRate,
    OptionGreeks,
    InstrumentStatus,
    InstrumentClose,
    Custom,
    #[cfg(feature = "defi")]
    Defi,
}

impl From<&Data> for DataKind {
    fn from(data: &Data) -> Self {
        match data {
            Data::Instrument(_) => Self::Instrument,
            Data::BookDelta(_) => Self::BookDelta,
            Data::BookDeltas(_) => Self::BookDeltas,
            Data::BookDepth(_) => Self::BookDepth,
            Data::Quote(_) => Self::Quote,
            Data::Trade(_) => Self::Trade,
            Data::Bar(_) => Self::Bar,
            Data::MarkPrice(_) => Self::MarkPrice,
            Data::IndexPrice(_) => Self::IndexPrice,
            Data::FundingRate(_) => Self::FundingRate,
            Data::OptionGreeks(_) => Self::OptionGreeks,
            Data::InstrumentStatus(_) => Self::InstrumentStatus,
            Data::InstrumentClose(_) => Self::InstrumentClose,
            Data::Custom(_) => Self::Custom,
            #[cfg(feature = "defi")]
            Data::Defi(_) => Self::Defi,
            // Compatibility storage keeps the original `Data` values
            #[cfg(not(feature = "defi"))]
            #[allow(
                unreachable_patterns,
                reason = "DeFi variants can exist without this crate's defi feature"
            )]
            _ => Self::Custom,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nautilus_core::UnixNanos;
    use nautilus_model::{
        data::{
            Data, DataRef, FundingRateUpdate, IndexPriceUpdate, MarkPriceUpdate, OptionGreeks,
            QuoteTick,
            stubs::{
                stub_bar, stub_custom_data, stub_delta, stub_deltas, stub_depth10,
                stub_instrument_close, stub_instrument_status, stub_trade_ethusdt_buy,
            },
        },
        identifiers::InstrumentId,
        instruments::{InstrumentAny, stubs::equity_aapl},
        types::Price,
    };
    use rstest::rstest;

    use super::*;
    #[cfg(feature = "defi")]
    use crate::replay::fixtures::{defi_pool_snapshot, defi_snapshot};

    #[rstest]
    fn test_homogeneous_data_uses_typed_storage_for_every_non_defi_static_variant() {
        let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
        let data = vec![
            Data::Instrument(Box::new(InstrumentAny::Equity(equity_aapl()))),
            Data::BookDelta(stub_delta()),
            Data::BookDeltas(Box::new(stub_deltas())),
            Data::BookDepth(Box::new(stub_depth10())),
            Data::Quote(QuoteTick::default()),
            Data::Trade(stub_trade_ethusdt_buy()),
            Data::Bar(stub_bar()),
            Data::MarkPrice(MarkPriceUpdate::new(
                instrument_id,
                Price::from("100.10"),
                UnixNanos::from(7),
                UnixNanos::from(8),
            )),
            Data::IndexPrice(IndexPriceUpdate::new(
                instrument_id,
                Price::from("100.20"),
                UnixNanos::from(9),
                UnixNanos::from(10),
            )),
            Data::FundingRate(FundingRateUpdate::new(
                instrument_id,
                "0.0001".parse().unwrap(),
                Some(480),
                Some(UnixNanos::from(12)),
                UnixNanos::from(11),
                UnixNanos::from(12),
            )),
            Data::OptionGreeks(OptionGreeks {
                instrument_id,
                ts_event: UnixNanos::from(13),
                ts_init: UnixNanos::from(14),
                ..OptionGreeks::default()
            }),
            Data::InstrumentStatus(stub_instrument_status()),
            Data::InstrumentClose(stub_instrument_close()),
        ];
        assert_eq!(
            data.len(),
            13,
            "every typed static Data variant needs a case"
        );

        for item in data {
            let batch = ReplayBatch::from_data(vec![item]);

            assert_eq!(batch.len(), 1);

            match (&batch, batch.get(0)) {
                (ReplayBatch::Typed(DataBatch::Instrument(_)), Some(DataRef::Instrument(_)))
                | (ReplayBatch::Typed(DataBatch::BookDelta(_)), Some(DataRef::BookDelta(_)))
                | (ReplayBatch::Typed(DataBatch::BookDeltas(_)), Some(DataRef::BookDeltas(_)))
                | (ReplayBatch::Typed(DataBatch::BookDepth(_)), Some(DataRef::BookDepth(_)))
                | (ReplayBatch::Typed(DataBatch::Quote(_)), Some(DataRef::Quote(_)))
                | (ReplayBatch::Typed(DataBatch::Trade(_)), Some(DataRef::Trade(_)))
                | (ReplayBatch::Typed(DataBatch::Bar(_)), Some(DataRef::Bar(_)))
                | (ReplayBatch::Typed(DataBatch::MarkPrice(_)), Some(DataRef::MarkPrice(_)))
                | (ReplayBatch::Typed(DataBatch::IndexPrice(_)), Some(DataRef::IndexPrice(_)))
                | (ReplayBatch::Typed(DataBatch::FundingRate(_)), Some(DataRef::FundingRate(_)))
                | (
                    ReplayBatch::Typed(DataBatch::OptionGreeks(_)),
                    Some(DataRef::OptionGreeks(_)),
                )
                | (
                    ReplayBatch::Typed(DataBatch::InstrumentStatus(_)),
                    Some(DataRef::InstrumentStatus(_)),
                )
                | (
                    ReplayBatch::Typed(DataBatch::InstrumentClose(_)),
                    Some(DataRef::InstrumentClose(_)),
                ) => {}
                _ => panic!("data did not use its typed batch: {batch:?}"),
            }
        }
    }

    #[rstest]
    fn test_empty_data_uses_empty_compatibility_batch() {
        let mut batch = ReplayBatch::from_data(Vec::new());

        assert!(matches!(batch, ReplayBatch::Compatibility(_)));
        assert_eq!(batch.len(), 0);
        assert!(batch.get(0).is_none());
        assert_eq!(batch.get_owned(0), None);
        assert_eq!(batch.take_owned(0), None);
        assert_eq!(batch.ts_consumed(), None);
    }

    #[rstest]
    fn test_homogeneous_data_preserves_item_order() {
        let first = QuoteTick {
            ts_init: UnixNanos::from(7),
            ..QuoteTick::default()
        };

        let second = QuoteTick {
            ts_init: UnixNanos::from(3),
            ..QuoteTick::default()
        };

        let batch = ReplayBatch::from_data(vec![Data::Quote(first), Data::Quote(second)]);

        assert_eq!(batch.len(), 2);
        assert!(matches!(batch.get(0), Some(DataRef::Quote(q)) if q == &first));
        assert!(matches!(batch.get(1), Some(DataRef::Quote(q)) if q == &second));
        assert!(batch.get(2).is_none());
        assert_eq!(batch.get_owned(0), Some(Data::Quote(first)));
        assert_eq!(batch.ts_consumed(), None);
    }

    #[rstest]
    fn test_mixed_data_remains_one_compatibility_batch() {
        let batch = ReplayBatch::from_data(vec![
            Data::Quote(QuoteTick::default()),
            Data::BookDeltas(Box::new(stub_deltas())),
            Data::Quote(QuoteTick::default()),
        ]);

        assert!(matches!(batch, ReplayBatch::Compatibility(_)));
        assert_eq!(batch.len(), 3);
        assert!(matches!(batch.get(0), Some(DataRef::Quote(_))));
        assert!(matches!(batch.get(1), Some(DataRef::BookDeltas(_))));
        assert!(matches!(batch.get(2), Some(DataRef::Quote(_))));
    }

    #[rstest]
    fn test_custom_data_remains_compatible_without_cloning() {
        let custom = stub_custom_data(7, 42, None, Some("CUSTOM.SIM".to_string()));
        let payload = Arc::clone(&custom.data);
        let batch = ReplayBatch::from_data(vec![Data::Custom(custom)]);

        assert!(matches!(batch, ReplayBatch::Compatibility(_)));
        assert_eq!(Arc::strong_count(&payload), 2);
        assert!(matches!(batch.get(0), Some(DataRef::Custom(_))));
    }

    #[rstest]
    fn test_deltas_conversion_moves_inner_allocation() {
        let deltas = stub_deltas();
        let deltas_len = deltas.deltas.len();
        let deltas_ptr = deltas.deltas.as_ptr();
        let batch = ReplayBatch::from_data(vec![Data::BookDeltas(Box::new(deltas))]);

        let Some(DataRef::BookDeltas(converted)) = batch.get(0) else {
            panic!("expected deltas batch item");
        };

        assert!(matches!(
            batch,
            ReplayBatch::Typed(DataBatch::BookDeltas(_))
        ));
        assert_eq!(batch.len(), 1);
        assert_eq!(converted.deltas.len(), deltas_len);
        assert_eq!(converted.deltas.as_ptr(), deltas_ptr);
    }

    #[rstest]
    fn test_book_deltas_take_owned_moves_once_and_records_ts_consumed() {
        let mut deltas = Box::new(stub_deltas());
        deltas.ts_init = UnixNanos::from(42);
        let expected = deltas.clone();
        let box_ptr = std::ptr::from_ref(deltas.as_ref());
        let rows_ptr = deltas.deltas.as_ptr();

        let mut batch = ReplayBatch::from_book_deltas(deltas);

        assert_eq!(batch.len(), 1);

        let Some(DataRef::BookDeltas(peeked)) = batch.get(0) else {
            panic!("expected book deltas batch item");
        };

        assert_eq!(peeked.instrument_id, expected.instrument_id);
        assert_eq!(peeked.deltas, expected.deltas);
        assert_eq!(peeked.flags, expected.flags);
        assert_eq!(peeked.sequence, expected.sequence);
        assert_eq!(peeked.ts_event, expected.ts_event);
        assert_eq!(peeked.ts_init, expected.ts_init);
        assert!(batch.get(1).is_none());
        assert_eq!(batch.ts_consumed(), None);
        assert_eq!(batch.take_owned(1), None);
        assert_eq!(batch.len(), 1);

        let Some(Data::BookDeltas(taken)) = batch.take_owned(0) else {
            panic!("expected owned book deltas");
        };

        assert_eq!(std::ptr::from_ref(taken.as_ref()), box_ptr);
        assert_eq!(taken.deltas.as_ptr(), rows_ptr);
        assert_eq!(taken.instrument_id, expected.instrument_id);
        assert_eq!(taken.deltas, expected.deltas);
        assert_eq!(taken.flags, expected.flags);
        assert_eq!(taken.sequence, expected.sequence);
        assert_eq!(taken.ts_event, expected.ts_event);
        assert_eq!(taken.ts_init, expected.ts_init);
        assert_eq!(batch.len(), 0);
        assert!(batch.get(0).is_none());
        assert_eq!(batch.take_owned(0), None);
        assert_eq!(batch.ts_consumed(), Some(UnixNanos::from(42)));
    }

    #[cfg(feature = "defi")]
    #[rstest]
    fn test_defi_data_uses_typed_storage() {
        let expected = defi_pool_snapshot(5, 6, 12, "0xabc", 3, 4);
        let batch = ReplayBatch::from_data(vec![defi_snapshot(5, 6, 12, "0xabc", 3, 4)]);

        assert!(matches!(batch, ReplayBatch::Typed(DataBatch::Defi(_))));
        assert_eq!(batch.len(), 1);
        assert!(matches!(
            batch.get(0),
            Some(DataRef::Defi(snapshot)) if snapshot == &expected
        ));
    }
}
