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

#![expect(
    clippy::missing_errors_doc,
    reason = "Feather writer public methods forward encoding and file IO errors directly"
)]

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    any::Any,
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Debug,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::Sender,
    },
};

use ahash::AHashMap;
use datafusion::arrow::{
    array::{ArrayRef, BooleanArray, DictionaryArray},
    compute::{concat_batches, filter_record_batch, not},
    datatypes::{DataType, Field, Int32Type, Schema, SchemaRef},
    error::ArrowError,
    ipc::{reader::StreamReader, writer::StreamWriter},
    record_batch::RecordBatch,
};
use jiff::{
    SignedDuration,
    civil::Time,
    tz::{AmbiguousOffset, TimeZone},
};
use nautilus_common::{clock::Clock, live::LiveClock};
use nautilus_core::{DurationNanos, UnixNanos, time::nanos_since_unix_epoch};
use nautilus_model::{
    data::{
        Bar, CustomData, CustomDataTrait, Data, DataBatch, DataType as CustomDataType,
        FundingRateUpdate, IndexPriceUpdate, InstrumentStatus, MarkPriceUpdate, NautilusDataType,
        OptionGreeks, OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick,
        close::InstrumentClose,
        encode_custom_to_arrow, get_arrow_schema,
        greeks::{GreeksData, PortfolioGreeks},
    },
    events::{
        AccountState, OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled,
        OrderDenied, OrderEmulated, OrderEventAny, OrderExpired, OrderFillVoided, OrderFilled,
        OrderInitialized, OrderModifyDenied, OrderModifyRejected, OrderPendingCancel,
        OrderPendingUpdate, OrderRejected, OrderReleased, OrderSnapshot, OrderSubmitted,
        OrderTriggered, OrderUpdated, PositionAdjusted, PositionChanged, PositionClosed,
        PositionEvent, PositionOpened, PositionSnapshot,
    },
    instruments::{InstrumentAny, NautilusInstrumentType},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
};
use nautilus_serialization::{
    arrow::{
        EncodeToRecordBatch, KEY_TYPE_NAME, U64ColumnRef, catalog_identifier_from_metadata,
        record_batch_with_identifier_column, schema_with_identifier_column,
    },
    ensure_custom_data_registered,
};

use crate::{
    catalog::{
        session::DEFAULT_DATA_BATCH_CHUNK_SIZE,
        types::{
            CatalogDataType, CatalogFamily, data_path_prefix, instrument_path_prefix,
            record_path_prefix,
        },
    },
    common::{
        custom::{
            augment_batch_with_data_type_column, schema_with_data_type_column,
            validate_custom_catalog_schema,
        },
        metadata::record_batch_ts_init_range,
    },
    writer::{
        filter::{WriterRecordFilter, catalog_family},
        subscription::StreamingSinkSubscription,
        traits::{StreamingDataSink, StreamingSink},
    },
};

pub(crate) type FeatherWriteCommand =
    Box<dyn FnOnce(&mut FeatherWriter) -> Result<(), Box<dyn std::error::Error>> + Send + 'static>;

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err transfers ownership of the boxed writer error"
)]
pub(crate) fn feather_error(e: Box<dyn std::error::Error>) -> anyhow::Error {
    anyhow::anyhow!("{e}")
}

macro_rules! define_builtin_data_batch_dispatch {
    ($(($variant:ident, $type:ident, $data:ident, $batch:ident, $prefix:literal)),+ $(,)?) => {
        fn write_builtin_data_batch(
            writer: &mut FeatherWriter,
            batch: &DataBatch,
        ) -> Option<Result<(), Box<dyn std::error::Error>>> {
            match batch {
                $(
                    DataBatch::$batch(data) => Some(writer.write_batch(data.as_ref().to_vec())),
                )+
                _ => None,
            }
        }
    };
}

nautilus_model::for_each_data_type!(define_builtin_data_batch_dispatch);

pub(crate) const NAUTILUS_ARROW_METADATA_ID_COLUMN: &str = "nautilus_metadata_id";
pub(crate) const NAUTILUS_ARROW_METADATA_JSON_COLUMN: &str = "nautilus_metadata_json";

/// Arrow type of the staged metadata columns; rows of one flush share a few distinct values.
pub(crate) fn staged_metadata_data_type() -> DataType {
    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
}

pub(crate) fn staged_metadata_array<'a>(values: impl IntoIterator<Item = &'a str>) -> ArrayRef {
    Arc::new(values.into_iter().collect::<DictionaryArray<Int32Type>>())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StagedArrowMetadataRow {
    metadata_id: String,
    metadata_json: String,
}

/// An open file and the catalog type it stages; each instrument class stages its own file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileWriterPath {
    path: PathBuf,
    data_type: CatalogDataType,
}

/// Minimal `Send` time source for streaming writers.
///
/// `Live` reads the wall clock directly; `Test` reads a shared atomic that the
/// owner of the source clock (e.g. a PyO3 wrapper holding a `VirtualClock`)
/// refreshes before forwarding writer calls.
#[derive(Clone, Debug)]
pub enum WriterClock {
    /// Wall-clock time via [`nanos_since_unix_epoch`].
    Live,
    /// Externally driven time stored in a shared atomic (nanoseconds since the UNIX epoch).
    Test(Arc<AtomicU64>),
}

impl WriterClock {
    /// Returns the current timestamp in nanoseconds since the UNIX epoch.
    #[must_use]
    pub fn timestamp_ns(&self) -> UnixNanos {
        match self {
            Self::Live => UnixNanos::from(nanos_since_unix_epoch()),
            Self::Test(shared) => UnixNanos::from(shared.load(Ordering::Relaxed)),
        }
    }

    /// Builds a writer clock from a shared `dyn Clock`.
    ///
    /// Returns [`WriterClock::Live`] for a [`LiveClock`]. For any other clock
    /// (e.g. `VirtualClock`) it returns a [`WriterClock::Test`] source seeded with
    /// the clock's current time, plus the shared atomic the caller must refresh
    /// from the source clock before each forwarded writer call.
    #[must_use]
    pub fn from_shared_clock(clock: &Rc<RefCell<dyn Clock>>) -> (Self, Option<Arc<AtomicU64>>) {
        let borrowed = clock.borrow();
        let any_ref: &dyn Any = &*borrowed;
        if any_ref.downcast_ref::<LiveClock>().is_some() {
            (Self::Live, None)
        } else {
            let shared = Arc::new(AtomicU64::new(borrowed.timestamp_ns().as_u64()));
            (Self::Test(Arc::clone(&shared)), Some(shared))
        }
    }
}

fn record_batch_with_delta_staged_metadata(
    batch: &RecordBatch,
    metadata_rows: &[StagedArrowMetadataRow],
) -> anyhow::Result<RecordBatch> {
    anyhow::ensure!(
        batch.num_rows() == metadata_rows.len(),
        "Delta Feather staging metadata row count {} does not match batch row count {}",
        metadata_rows.len(),
        batch.num_rows()
    );
    anyhow::ensure!(
        batch
            .schema()
            .index_of(NAUTILUS_ARROW_METADATA_ID_COLUMN)
            .is_err(),
        "Delta Feather staging schema already has {NAUTILUS_ARROW_METADATA_ID_COLUMN}"
    );
    anyhow::ensure!(
        batch
            .schema()
            .index_of(NAUTILUS_ARROW_METADATA_JSON_COLUMN)
            .is_err(),
        "Delta Feather staging schema already has {NAUTILUS_ARROW_METADATA_JSON_COLUMN}"
    );

    let mut fields = batch
        .schema()
        .fields()
        .iter()
        .map(|field| {
            Arc::new(Field::new(
                field.name().clone(),
                field.data_type().clone(),
                field.is_nullable(),
            ))
        })
        .collect::<Vec<_>>();

    fields.push(Arc::new(Field::new(
        NAUTILUS_ARROW_METADATA_ID_COLUMN,
        staged_metadata_data_type(),
        false,
    )));
    fields.push(Arc::new(Field::new(
        NAUTILUS_ARROW_METADATA_JSON_COLUMN,
        staged_metadata_data_type(),
        false,
    )));

    let mut columns = batch.columns().to_vec();
    columns.push(staged_metadata_array(
        metadata_rows.iter().map(|row| row.metadata_id.as_str()),
    ));
    columns.push(staged_metadata_array(
        metadata_rows.iter().map(|row| row.metadata_json.as_str()),
    ));

    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

fn arrow_metadata_row<'a>(
    metadata: impl IntoIterator<Item = (&'a String, &'a String)>,
    fields: &arrow::datatypes::Fields,
) -> anyhow::Result<StagedArrowMetadataRow> {
    let schema_metadata = metadata.into_iter().collect::<BTreeMap<_, _>>();

    let field_metadata = fields
        .iter()
        .filter(|field| !field.metadata().is_empty())
        .map(|field| {
            (
                field.name().clone(),
                field
                    .metadata()
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<BTreeMap<_, _>>(),
            )
        })
        .collect::<BTreeMap<_, _>>();

    let metadata_json = serde_json::to_string(&serde_json::json!({
        "format_version": 1,
        "schema_metadata": schema_metadata,
        "field_metadata": field_metadata,
    }))?;
    let metadata_id = staged_metadata_id(&serde_json::to_string(&schema_metadata)?);

    Ok(StagedArrowMetadataRow {
        metadata_id,
        metadata_json,
    })
}

/// Canonical schema-level metadata JSON: keys serialized in sorted order.
///
/// The staged metadata id hashes this exact string so readers can verify the schema metadata
/// independently of its storage location.
pub(crate) fn canonical_metadata_json<'a>(
    metadata: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> anyhow::Result<String> {
    Ok(serde_json::to_string(
        &metadata.into_iter().collect::<BTreeMap<_, _>>(),
    )?)
}

pub(crate) fn staged_metadata_id(metadata_json: &str) -> String {
    format!("blake3:{}", blake3::hash(metadata_json.as_bytes()).to_hex())
}

/// File extension of a sealed Feather stream file.
pub(crate) const FEATHER_EXTENSION: &str = "feather";

/// File extension of a Feather stream file that is still being appended to.
pub(crate) const FEATHER_PARTIAL_EXTENSION: &str = "feather.partial";

/// File extension of a sealed Feather stream file that promotion refused, which later
/// promotions skip.
pub(crate) const FEATHER_REFUSED_EXTENSION: &str = "feather.refused";

/// File extension of the copy a promotion seal makes of a file's newest rows before cutting them
/// off it.
pub(crate) const FEATHER_HELD_EXTENSION: &str = "feather.held";

/// An open local Feather file that appends Arrow IPC stream batches.
///
/// Batches go to `{name}.feather.partial`, which is renamed to `{name}.feather` when the file is
/// sealed, so readers listing `.feather` files only see complete streams. The file stays
/// exclusively locked until it is sealed, so [`recover_partial_feather_files`] can tell an open
/// file from one its writer abandoned. Written rows are
/// buffered and appended as one record batch on flush, on seal, when the buffer reaches
/// [`DEFAULT_DATA_BATCH_CHUNK_SIZE`] rows, or when size rotation may be due, because each IPC
/// batch carries a message header that outweighs a single row.
///
/// The rows at the file's last `ts_init` are kept apart while nothing follows them, as the newest
/// rows: a later write can still share their `ts_init`, so a promotion seal moves them to the next
/// file (`FeatherWriter::seal_for_promotion`). A row with a later `ts_init` makes them older rows.
/// So does a late row, one before the last `ts_init`, and the file then has no newest rows until a
/// row with a later `ts_init` arrives. After older rows, the newest rows stay in memory once
/// written, for a promotion seal to copy, and at that same row count they move to the next file at
/// once (`FeatherWriter::stage_batch_writes`). A file holding nothing else is never cut, so they
/// are written at that count and not kept.
///
/// Only a writer whose promotion seal holds them keeps them apart
/// (`FeatherWriter::with_hold_newest`); otherwise every row is an older row.
struct FeatherFile {
    writer: StreamWriter<CountingWriter<BufWriter<File>>>,
    partial_path: PathBuf,
    path: PathBuf,
    schema: SchemaRef,
    max_size: Option<u64>,
    buffer: Vec<RecordBatch>,
    buffer_rows: usize,
    buffer_bytes: u64,
    /// The largest `ts_init` written, which the next file's rows must exceed.
    last_ts_init: Option<u64>,
    /// The file reached `max_size`; the next row with a later `ts_init` opens a new file.
    size_rotation_due: bool,
    newest: Option<NewestRows>,
    has_older_rows: bool,
    hold_newest: bool,
}

/// The rows at a file's last `ts_init`, which follow every other row of the file.
#[derive(Default)]
struct NewestRows {
    batches: Vec<RecordBatch>,
    rows: usize,
    /// How many of `batches` the file has written.
    written: usize,
    unwritten_bytes: u64,
    /// The file size before the first written batch, where cutting the rows off the file ends it.
    offset: Option<u64>,
}

impl NewestRows {
    fn push(&mut self, batch: RecordBatch) {
        self.rows += batch.num_rows();
        self.unwritten_bytes += batch.get_array_memory_size() as u64;
        self.batches.push(batch);
    }
}

impl FeatherFile {
    fn create(
        path: &Path,
        schema: &Schema,
        rotation_config: &RotationConfig,
        hold_newest: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let partial_path = path.with_extension(FEATHER_PARTIAL_EXTENSION);
        let file = Self::reserve_partial(path, &partial_path)?;
        Self::create_at(
            file,
            path,
            partial_path,
            schema,
            rotation_config,
            hold_newest,
        )
    }

    fn reserve_partial(path: &Path, partial_path: &Path) -> io::Result<File> {
        let file = Self::open_new(partial_path)?;
        if let Err(e) = Self::check_destination(path) {
            drop(file);
            let _ = fs::remove_file(partial_path);
            return Err(e);
        }

        Ok(file)
    }

    // A competing writer can finish between path selection and reservation
    fn check_destination(path: &Path) -> io::Result<()> {
        if path.try_exists()?
            || path
                .with_extension(FEATHER_REFUSED_EXTENSION)
                .try_exists()?
            || path.with_extension(FEATHER_HELD_EXTENSION).try_exists()?
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("Feather destination {} already exists", path.display()),
            ));
        }

        Ok(())
    }

    fn open_new(partial_path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(partial_path)
    }

    fn create_at(
        file: File,
        path: &Path,
        partial_path: PathBuf,
        schema: &Schema,
        rotation_config: &RotationConfig,
        hold_newest: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        // Recovery can briefly lock a new, empty file before its writer does, so wait it out
        file.lock().map_err(|e| {
            format!(
                "Failed to lock Feather file {}: {e}",
                partial_path.display()
            )
        })?;

        let writer = StreamWriter::try_new(CountingWriter::new(BufWriter::new(file)), schema)?;

        let max_size = match rotation_config {
            RotationConfig::Size { max_size } => Some(*max_size),
            _ => None,
        };

        Ok(Self {
            writer,
            partial_path,
            path: path.to_path_buf(),
            schema: Arc::new(schema.clone()),
            max_size,
            buffer: Vec::new(),
            buffer_rows: 0,
            buffer_bytes: 0,
            last_ts_init: None,
            size_rotation_due: false,
            newest: None,
            has_older_rows: false,
            hold_newest,
        })
    }

    // Appends the batches and notes when size rotation is due
    fn write_record_batches(
        &mut self,
        batches: &[RecordBatch],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let batches = batches
            .iter()
            .filter(|batch| batch.num_rows() > 0)
            .map(|batch| {
                if batch.schema() == self.schema {
                    Ok(batch.clone())
                } else {
                    RecordBatch::try_new(self.schema.clone(), batch.columns().to_vec())
                }
            })
            .collect::<Result<Vec<_>, ArrowError>>()?;

        self.stage(batches)?;

        if self.buffer_rows >= DEFAULT_DATA_BATCH_CHUNK_SIZE {
            self.write_older()?;
        }

        // Nothing cuts a file holding only its newest rows (see the type docs)
        if !self.has_older_rows && self.newest_rows() >= DEFAULT_DATA_BATCH_CHUNK_SIZE {
            self.write_newest()?;
        }

        self.check_size_rotation()?;
        Ok(())
    }

    fn newest_rows(&self) -> usize {
        self.newest.as_ref().map_or(0, |newest| newest.rows)
    }

    fn newest_is_full(&self) -> bool {
        self.has_older_rows && self.newest_rows() >= DEFAULT_DATA_BATCH_CHUNK_SIZE
    }

    // Writes the rows once the file may reach `max_size`, and notes when it has
    fn check_size_rotation(&mut self) -> Result<(), ArrowError> {
        let Some(max_size) = self.max_size else {
            return Ok(());
        };

        let newest_bytes = self
            .newest
            .as_ref()
            .map_or(0, |newest| newest.unwritten_bytes);

        // The in-memory size only estimates the encoded size, so write before the exact check
        if self.size() + self.buffer_bytes + newest_bytes >= max_size {
            self.write_older()?;
            self.write_newest()?;
        }

        self.size_rotation_due = self.size() >= max_size;
        Ok(())
    }

    // Buffers the rows at the batches' newest `ts_init` as the newest rows, and the others before
    // them. Batches written together are staged together, so whatever their order, the rows they
    // hold at one `ts_init` stay together. A file that does not hold them back keeps write order.
    fn stage(&mut self, batches: Vec<RecordBatch>) -> anyhow::Result<()> {
        if batches.is_empty() {
            return Ok(());
        }

        let (first, last) = record_batch_ts_init_range(&batches)?;

        if !self.hold_newest {
            for batch in batches {
                self.push_older(batch);
            }

            self.last_ts_init = self.last_ts_init.max(Some(last));
            return Ok(());
        }

        if first == last
            && self.last_ts_init == Some(last)
            && let Some(newest) = &mut self.newest
        {
            for batch in batches {
                newest.push(batch);
            }

            return Ok(());
        }

        self.release_newest();

        if self.last_ts_init.is_some_and(|file_last| last <= file_last) {
            for batch in batches {
                self.push_older(batch);
            }

            return Ok(());
        }

        let mut newest = NewestRows::default();

        for batch in batches {
            let (batch_first, batch_last) =
                record_batch_ts_init_range(std::slice::from_ref(&batch))?;

            if batch_first == last {
                newest.push(batch);
            } else if batch_last < last {
                self.push_older(batch);
            } else {
                let (older, at_last) = split_at_ts_init(&batch, last)?;
                self.push_older(older);
                newest.push(at_last);
            }
        }

        self.newest = Some(newest);
        self.last_ts_init = Some(last);
        Ok(())
    }

    fn push_older(&mut self, batch: RecordBatch) {
        self.has_older_rows = true;
        self.buffer_rows += batch.num_rows();
        self.buffer_bytes += batch.get_array_memory_size() as u64;
        self.buffer.push(batch);
    }

    // The newest rows become older rows, written after the ones the file has written
    fn release_newest(&mut self) {
        if let Some(newest) = self.newest.take() {
            self.has_older_rows = true;

            for batch in newest.batches.into_iter().skip(newest.written) {
                self.push_older(batch);
            }
        }
    }

    fn write_older(&mut self) -> Result<(), ArrowError> {
        if self.buffer.is_empty() {
            return Ok(());
        }

        let batch = concat_batches(&self.schema, &self.buffer)?;
        self.buffer.clear();
        self.buffer_rows = 0;
        self.buffer_bytes = 0;
        self.writer.write(&batch)
    }

    // Writes the newest rows after the older ones as their own batch, so a promotion seal can cut
    // them off the end of the file.
    fn write_newest(&mut self) -> Result<(), ArrowError> {
        let size = self.size();

        let Some(newest) = &mut self.newest else {
            return Ok(());
        };

        if newest.written == newest.batches.len() {
            return Ok(());
        }

        let batch = concat_batches(&self.schema, &newest.batches[newest.written..])?;
        newest.batches.truncate(newest.written);
        newest.unwritten_bytes = 0;

        // Kept, one batch per write, only where a promotion seal can cut them off
        if self.has_older_rows {
            newest.batches.push(batch.clone());
            newest.written = newest.batches.len();
            newest.offset.get_or_insert(size);
        } else {
            newest.rows = 0;
        }

        self.writer.write(&batch)
    }

    // Opens the file at `path` with a durable copy of this file's newest rows as its first rows
    fn copy_newest(
        &self,
        path: &Path,
        rotation_config: &RotationConfig,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let held_path = self.path.with_extension(FEATHER_HELD_EXTENSION);
        let file = Self::open_new(&held_path)?;

        let mut copy = Self::create_at(
            file,
            path,
            held_path.clone(),
            &self.schema,
            rotation_config,
            self.hold_newest,
        )
        .inspect_err(|_| {
            let _ = fs::remove_file(&held_path);
        })?;

        let mut newest = NewestRows::default();

        for batch in self.newest.iter().flat_map(|newest| &newest.batches) {
            newest.push(batch.clone());
        }

        copy.newest = Some(newest);
        copy.last_ts_init = self.last_ts_init;
        // The copy must be durable before the rows are cut off this file
        if let Err(e) = copy
            .flush_and_sync()
            .and_then(|()| copy.check_size_rotation())
        {
            drop(copy);
            let _ = fs::remove_file(held_path);
            return Err(e.into());
        }

        Ok(copy)
    }

    // Drops the newest rows and cuts the ones written off the end of the file
    fn cut_newest(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.write_older()?;
        self.writer.flush()?;

        if let Some(offset) = self.newest.take().and_then(|newest| newest.offset) {
            let counting = self.writer.get_mut();
            let file = counting.inner.get_mut();
            file.set_len(offset)?;
            file.seek(SeekFrom::Start(offset))?;
            counting.bytes = offset;
        }

        Ok(())
    }

    // The held copy becomes this file's partial file, its open state before sealing
    fn move_to_partial_path(&mut self) -> io::Result<()> {
        let partial_path = self.path.with_extension(FEATHER_PARTIAL_EXTENSION);

        // Reserve the name before rename can replace an existing writer's partial file
        let reservation = Self::reserve_partial(&self.path, &partial_path)?;
        // The directory entry reserves the name, and Windows filesystems may require a closed handle
        drop(reservation);

        if let Err(e) = fs::rename(&self.partial_path, &partial_path) {
            let _ = fs::remove_file(&partial_path);
            return Err(e);
        }

        self.partial_path = partial_path;
        Ok(())
    }

    fn size(&self) -> u64 {
        self.writer.get_ref().bytes
    }

    fn flush(&mut self) -> Result<(), ArrowError> {
        self.write_older()?;
        self.write_newest()?;
        self.writer.flush()
    }

    fn flush_and_sync(&mut self) -> Result<(), ArrowError> {
        self.flush()?;
        self.writer.get_ref().inner.get_ref().sync_all()?;
        Ok(())
    }

    fn seal(mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.release_newest();
        self.write_older()?;
        self.writer.finish()?;
        let file = self
            .writer
            .into_inner()?
            .inner
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        file.sync_all()?;

        // Renaming before the file closes keeps it locked until it is sealed
        fs::rename(&self.partial_path, &self.path)?;
        Ok(())
    }
}

/// Counts the bytes written through the inner writer.
struct CountingWriter<W> {
    inner: W,
    bytes: u64,
}

impl<W> CountingWriter<W> {
    const fn new(inner: W) -> Self {
        Self { inner, bytes: 0 }
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Configuration for file rotation.
///
/// Time rotations are decided by the rows' `ts_init`, not the wall clock, and no rotation splits
/// rows of one `ts_init` over two files (`FeatherWriter::rotated_for`): the catalog requires the
/// promoted files' `ts_init` ranges to be disjoint.
///
/// That guarantee holds only while a staged type's `ts_init` does not decrease across its
/// identifiers. A rotation compares a row with the open file alone, so a late row at or before a
/// sealed file's last `ts_init` lands in a later file, which can then overlap the sealed file's
/// range and fail promotion.
#[derive(Clone, Debug)]
pub enum RotationConfig {
    /// Rotate based on file size, before the next row with a later `ts_init`.
    Size {
        /// Maximum buffer size in bytes before rotation.
        max_size: u64,
    },
    /// Rotate before the first row whose `ts_init` is an interval past the file's first row.
    Interval {
        /// Interval in nanoseconds.
        interval_ns: u64,
    },
    /// Rotate before the first row whose `ts_init` is at or after a scheduled time of day.
    ScheduledDates {
        /// Interval in nanoseconds.
        interval_ns: u64,
        /// Time of day for rotation (nanoseconds since midnight).
        rotation_time: UnixNanos,
        /// Timezone for rotation calculations.
        rotation_timezone: TimeZone,
    },
    /// No automatic rotation.
    NoRotation,
}

/// Streams encoded data into one local Feather file per data or record type, and per class for
/// instruments.
///
/// Rows of every identifier share their type's file. Each row carries its catalog `identifier`
/// and the Arrow metadata it was encoded with, such as its instrument's precision, so readers
/// restore per-row metadata the file schema cannot hold.
///
/// The [`Self::write`] method accepts a data value of generic type `T`, encodes it using `T`'s
/// metadata via `EncodeToRecordBatch`, routes it by `CatalogFamily`, and appends it to that key's
/// open file.
///
/// # File Lifecycle
///
/// Open files are tracked by their final `.feather` paths, while writes go to `.feather.partial`
/// files. Sealing completes the stream and renames the partial file to its final path. A file is
/// sealed and replaced only on rotation, a promotion seal, [`Self::seal`], or [`Self::close`].
///
/// # Flushing
///
/// [`Self::flush`] pushes buffered bytes to disk without starting a new file. `flush_interval_ms`
/// controls automatic flushing in milliseconds; `0` disables automatic flushing.
pub struct FeatherWriter {
    directory: PathBuf,
    clock: WriterClock,
    rotation_config: RotationConfig,
    included_types: Option<HashSet<CatalogDataType>>,
    record_filter: Option<WriterRecordFilter>,
    writers: HashMap<FileWriterPath, FeatherFile>,
    path_sequences: HashMap<CatalogDataType, (UnixNanos, u64)>,
    sealed_tx: Option<Sender<PathBuf>>,
    hold_newest: bool,
    next_rotation_times: HashMap<FileWriterPath, UnixNanos>,
    flush_interval_ms: u64,
    last_flush_ns: UnixNanos,
    pending_write_error: Option<String>,
}

impl FeatherWriter {
    /// Creates a new [`FeatherWriter`] instance.
    #[must_use]
    pub fn new(
        directory: PathBuf,
        clock: WriterClock,
        rotation_config: RotationConfig,
        included_types: Option<HashSet<CatalogDataType>>,
        flush_interval_ms: Option<u64>,
    ) -> Self {
        let flush_interval_ms = flush_interval_ms.unwrap_or(1000); // Default 1 second
        let last_flush_ns = clock.timestamp_ns();

        Self {
            directory,
            clock,
            rotation_config,
            included_types,
            record_filter: None,
            writers: HashMap::new(),
            path_sequences: HashMap::new(),
            sealed_tx: None,
            hold_newest: false,
            next_rotation_times: HashMap::new(),
            flush_interval_ms,
            last_flush_ns,
            pending_write_error: None,
        }
    }

    /// Sets typed record-family filter for subsequent writes.
    #[must_use]
    pub fn with_record_filter(mut self, record_filter: Option<WriterRecordFilter>) -> Self {
        self.record_filter = record_filter;
        self
    }

    pub(crate) fn with_sealed_sender(mut self, sealed_tx: Sender<PathBuf>) -> Self {
        self.sealed_tx = Some(sealed_tx);
        self
    }

    // Sets whether a promotion seal holds back each file's newest rows (`hold_newest`)
    pub(crate) const fn with_hold_newest(mut self, hold_newest: bool) -> Self {
        self.hold_newest = hold_newest;
        self
    }

    /// Writes a single data value.
    ///
    /// This is the user entry point. The data is encoded into a `RecordBatch` and appended to the
    /// open file for its type, or for its class when the data is an instrument.
    pub fn write<T>(&mut self, data: T) -> Result<(), Box<dyn std::error::Error>>
    where
        T: EncodeToRecordBatch + CatalogFamily + 'static,
    {
        let metadata = T::metadata(&data);
        let identifier = catalog_identifier_from_metadata(&metadata);
        let data_type = Self::staged_data_type::<T>(&metadata)?;

        if !self.should_write_record(&data_type, identifier.as_deref()) {
            return Ok(());
        }

        let path = self.get_writer_path(data_type);

        // Create a new FileWriter if one does not exist.
        if !self.writers.contains_key(&path) {
            self.create_writer::<T>(path.clone(), &data)?;
        }

        // Encode the data into a RecordBatch using T's encoding logic.
        let batch = T::encode_batch(&metadata, &[data])?;
        let metadata_row = arrow_metadata_row(&metadata, batch.schema().fields())?;
        let batch = record_batch_with_identifier_column(batch, identifier.as_deref())?;
        let batch =
            record_batch_with_delta_staged_metadata(&batch, std::slice::from_ref(&metadata_row))?;

        // Write the RecordBatch to the appropriate FileWriter.
        self.stage_batch_writes(path, std::slice::from_ref(&batch))?;
        self.flush_if_due()
    }

    /// Writes a batch of data values as one or more `RecordBatch`es.
    ///
    /// Uses `T::chunk_metadata` to derive the file schema metadata. This protects
    /// types like `OrderBookDelta` from having their file metadata poisoned by a
    /// leading sentinel row (e.g. `BookAction::Clear`, which carries
    /// `price_precision=0, size_precision=0`).
    ///
    /// Rows are grouped by identifier so each group encodes with its own metadata before it is
    /// appended to the type's file. The groups of one file are staged together
    /// (`stage_batch_writes`): the groups come out of their map in hash order, and a rotation
    /// decided group by group could seal the file on a later group's row and put an earlier
    /// group's row, equal to the sealed file's last `ts_init`, in the next file.
    pub fn write_batch<T>(&mut self, data: Vec<T>) -> Result<(), Box<dyn std::error::Error>>
    where
        T: EncodeToRecordBatch + CatalogFamily + 'static,
    {
        if data.is_empty() || !self.should_write_family(&T::catalog_family()) {
            return Ok(());
        }

        let mut groups: AHashMap<Option<String>, (CatalogDataType, Vec<T>)> = AHashMap::new();

        for item in data {
            let metadata = T::metadata(&item);
            let identifier = catalog_identifier_from_metadata(&metadata);
            let data_type = Self::staged_data_type::<T>(&metadata)?;

            if !self.should_write_record(&data_type, identifier.as_deref()) {
                continue;
            }

            groups
                .entry(identifier)
                .or_insert_with(|| (data_type, Vec::new()))
                .1
                .push(item);
        }

        if groups.is_empty() {
            return Ok(());
        }

        let mut staged: Vec<(FileWriterPath, Vec<RecordBatch>)> = Vec::new();

        for (data_type, group) in groups.into_values() {
            let path = self.get_writer_path(data_type);
            let metadata = T::chunk_metadata(&group);

            if !self.writers.contains_key(&path) {
                self.create_writer_with_metadata::<T>(path.clone(), metadata.clone())?;
            }

            let identifier = catalog_identifier_from_metadata(&metadata);
            let batch = T::encode_batch(&metadata, &group)?;
            let metadata_rows = group
                .iter()
                .map(T::metadata)
                .map(|metadata| arrow_metadata_row(&metadata, batch.schema().fields()))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let batch = record_batch_with_identifier_column(batch, identifier.as_deref())?;
            let batch = record_batch_with_delta_staged_metadata(&batch, &metadata_rows)?;

            match staged.iter_mut().find(|(staged, _)| *staged == path) {
                Some((_, batches)) => batches.push(batch),
                None => staged.push((path, vec![batch])),
            }
        }

        for (path, batches) in staged {
            self.stage_batch_writes(path, &batches)?;
        }

        self.flush_if_due()
    }

    // Instrument classes have different fields, so each class stages its own file
    fn staged_data_type<T: CatalogFamily>(
        metadata: &HashMap<String, String>,
    ) -> Result<CatalogDataType, Box<dyn std::error::Error>> {
        let family = T::catalog_family();
        if family != CatalogDataType::Data(NautilusDataType::Instrument) {
            return Ok(family);
        }

        let class = metadata
            .get(KEY_TYPE_NAME)
            .ok_or("Instrument metadata has no type_name")?
            .parse::<NautilusInstrumentType>()?;
        Ok(CatalogDataType::Instrument(class))
    }

    /// Appends `batches` to the open file of `path`, or to the file opened after rotating it when
    /// their earliest `ts_init` is due one (`rotated_for`). The batches share that one decision,
    /// so rows written together land in one file whatever their order.
    fn stage_batch_writes(
        &mut self,
        path: FileWriterPath,
        batches: &[RecordBatch],
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.writers.contains_key(&path) {
            return Ok(());
        }

        let (first_ts, _) = record_batch_ts_init_range(batches)?;
        let mut path = self.rotated_for(path, first_ts)?;

        // Retry a failed handoff before taking more rows into a full group
        if self
            .writers
            .get(&path)
            .is_some_and(FeatherFile::newest_is_full)
        {
            self.hold_newest(&path)?;
            path = self.get_writer_path(path.data_type);
        }

        let Some(file) = self.writers.get_mut(&path) else {
            return Ok(());
        };

        if let Err(e) = file.write_record_batches(batches) {
            self.abandon_file(&path);
            return Err(e);
        }

        // Newest rows kept in memory move to the next file at the row cap (`FeatherFile`)
        if file.newest_is_full() {
            return self.hold_newest(&path);
        }

        Ok(())
    }

    /// The file a row of `path` at `ts_init` writes to: the open one, or the one opened after
    /// sealing it when a rotation is due.
    ///
    /// The catalog promotes each sealed file to one Parquet file and requires the files' `ts_init`
    /// ranges to be disjoint, so a rotation is decided by the row's own `ts_init` before the row is
    /// written: the first row at or after a scheduled boundary opens the next file, and a row
    /// sharing the `ts_init` of the file's last row stays in it whatever rotation is due. The
    /// wall clock would put the first row after a boundary in the old file, and a second row with
    /// the same `ts_init` (the prints of one fill) in the new one.
    fn rotated_for(
        &mut self,
        path: FileWriterPath,
        ts_init: u64,
    ) -> Result<FileWriterPath, Box<dyn std::error::Error>> {
        let scheduled = self.scheduled_rotation_due(&path, ts_init);
        let Some(file) = self.writers.get(&path) else {
            return Ok(path);
        };

        if !(scheduled || file.size_rotation_due)
            || file.last_ts_init.is_some_and(|last| ts_init <= last)
        {
            return Ok(path);
        }

        let schema = file.schema.clone();
        let data_type = path.data_type.clone();
        self.seal_file(&path)?;

        let path = self.reserve_writer_path(data_type);
        let file =
            FeatherFile::create(&path.path, &schema, &self.rotation_config, self.hold_newest)?;
        self.writers.insert(path.clone(), file);
        // This row is the new file's first: it sets the file's next rotation
        self.scheduled_rotation_due(&path, ts_init);
        Ok(path)
    }

    /// Returns whether the auto-flush interval has elapsed since the last flush.
    fn flush_is_due(&self) -> bool {
        if self.flush_interval_ms == 0 {
            return false; // Auto-flush disabled
        }

        let now_ns = self.clock.timestamp_ns();
        let elapsed_ms = now_ns.as_u64().saturating_sub(self.last_flush_ns.as_u64()) / 1_000_000;
        elapsed_ms >= self.flush_interval_ms
    }

    /// Flushes once the synchronous encode path completes, when the auto-flush interval elapsed.
    fn flush_if_due(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.flush_is_due() {
            self.flush()?;
        }

        Ok(())
    }

    /// Whether a row at `ts_init` falls at or after the next interval or scheduled rotation of
    /// `path`'s file. The file's first row sets that rotation from its own `ts_init`; sealing the
    /// file forgets it, so a due rotation stays due until the file is sealed.
    fn scheduled_rotation_due(&mut self, path: &FileWriterPath, ts_init: u64) -> bool {
        if let Some(next) = self.next_rotation_times.get(path) {
            return ts_init >= next.as_u64();
        }

        let next = match &self.rotation_config {
            RotationConfig::Interval { interval_ns } => {
                UnixNanos::from(ts_init) + DurationNanos::new(*interval_ns)
            }
            RotationConfig::ScheduledDates {
                interval_ns,
                rotation_time,
                rotation_timezone,
            } => Self::next_scheduled_rotation(
                UnixNanos::from(ts_init),
                *rotation_time,
                rotation_timezone,
                *interval_ns,
            ),
            _ => return false,
        };
        self.next_rotation_times.insert(path.clone(), next);
        false
    }

    /// The first scheduled rotation after `after`: today's `rotation_time` in `rotation_timezone`,
    /// advanced by `interval_ns` until it passes `after`.
    fn next_scheduled_rotation(
        after: UnixNanos,
        rotation_time: UnixNanos,
        rotation_timezone: &TimeZone,
        interval_ns: u64,
    ) -> UnixNanos {
        let now_utc = after.to_datetime_utc();
        let now_local = rotation_timezone.to_datetime(now_utc);

        let rotation_time_secs = u32::try_from(*rotation_time / 1_000_000_000).unwrap_or(0);
        let rotation_time_nanos = i32::try_from(*rotation_time % 1_000_000_000).unwrap_or(0);

        let rotation_time = if rotation_time_secs < 86_400 {
            Time::new(
                i8::try_from(rotation_time_secs / 3_600).unwrap_or(0),
                i8::try_from(rotation_time_secs % 3_600 / 60).unwrap_or(0),
                i8::try_from(rotation_time_secs % 60).unwrap_or(0),
                rotation_time_nanos,
            )
            .unwrap_or(Time::MIN)
        } else {
            Time::MIN
        };

        let local_rotation = now_local.date().to_datetime(rotation_time);
        let ambiguous = rotation_timezone.to_ambiguous_timestamp(local_rotation);

        let mut next_rotation = match ambiguous.offset() {
            AmbiguousOffset::Gap { .. } => now_utc,
            _ => ambiguous.earlier().unwrap_or(now_utc),
        };

        if next_rotation <= now_utc {
            // If the time has already passed today, we would usually add the interval
            // But let's align exactly with how Python does it:
            while next_rotation <= now_utc {
                next_rotation += SignedDuration::from_nanos_i128(i128::from(interval_ns));
            }
        }

        UnixNanos::from(u64::try_from(next_rotation.as_nanosecond()).unwrap_or(0))
    }

    // Seals the open file at `path`; the next write for its key opens a new file. A failed seal
    // leaves the stream unfinished, so the file is recovered to its complete batches instead.
    fn seal_file(&mut self, path: &FileWriterPath) -> Result<(), Box<dyn std::error::Error>> {
        self.next_rotation_times.remove(path);

        let Some(file) = self.writers.remove(path) else {
            return Ok(());
        };

        let partial_path = file.partial_path.clone();
        let result = file.seal().inspect_err(|_| {
            if let Some(adopted) = recover_released_feather_file(&partial_path) {
                self.notify_sealed(&adopted);
            }
        });

        self.notify_sealed(&path.path);
        result
    }

    // A failed append can leave a partial IPC message, so the file is recovered to its complete
    // batches rather than sealed as written; the next write for its key opens a new file.
    fn abandon_file(&mut self, path: &FileWriterPath) {
        self.next_rotation_times.remove(path);

        let Some(file) = self.writers.remove(path) else {
            return;
        };

        let partial_path = file.partial_path.clone();
        drop(file);

        log::error!(
            "Abandoned Feather file {} after a failed write",
            path.path.display()
        );

        let adopted = recover_released_feather_file(&partial_path);
        self.notify_sealed(&path.path);

        if let Some(adopted) = adopted {
            self.notify_sealed(&adopted);
        }
    }

    fn notify_sealed(&self, path: &Path) {
        if let Some(sealed_tx) = &self.sealed_tx
            && path.exists()
        {
            let _ = sealed_tx.send(path.to_path_buf());
        }
    }

    /// Creates (and inserts) a new `FileWriter` for type T.
    fn create_writer<T>(
        &mut self,
        path: FileWriterPath,
        data: &T,
    ) -> Result<(), Box<dyn std::error::Error>>
    where
        T: EncodeToRecordBatch + CatalogFamily + 'static,
    {
        self.create_writer_with_metadata::<T>(path, T::metadata(data))
    }

    /// Creates (and inserts) a new `FileWriter` for type T with pre-computed metadata.
    ///
    /// Use this variant when the caller has selected metadata from a chunk
    /// (e.g. via `T::chunk_metadata`) to avoid schema poisoning by sentinel rows.
    fn create_writer_with_metadata<T>(
        &mut self,
        path: FileWriterPath,
        metadata: HashMap<String, String>,
    ) -> Result<(), Box<dyn std::error::Error>>
    where
        T: EncodeToRecordBatch + CatalogFamily + 'static,
    {
        let schema = Self::schema_with_delta_staging_columns(&schema_with_identifier_column(
            &T::get_schema(Some(metadata)),
        ));

        let file =
            FeatherFile::create(&path.path, &schema, &self.rotation_config, self.hold_newest)?;
        self.writers.insert(path, file);
        Ok(())
    }

    /// Creates (and inserts) a new `FeatherBuffer` for custom data at the given path.
    fn create_custom_writer(
        &mut self,
        path: FileWriterPath,
        type_name: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if self.writers.contains_key(&path) {
            return Ok(());
        }

        let base_schema = get_arrow_schema(type_name).ok_or_else(|| {
            format!("Custom data type \"{type_name}\" is not registered for Arrow encoding")
        })?;

        let schema = schema_with_data_type_column(base_schema.as_ref(), type_name);

        let schema =
            Self::schema_with_delta_staging_columns(&schema_with_identifier_column(&schema));

        let file =
            FeatherFile::create(&path.path, &schema, &self.rotation_config, self.hold_newest)
                .map_err(|e| {
                    format!("Failed to create Feather file for custom {type_name}: {e}")
                })?;
        self.writers.insert(path, file);
        Ok(())
    }

    /// Encodes a single `CustomData` into a `RecordBatch` with `data_type` column (catalog-compatible).
    pub(crate) fn encode_custom_to_batch(
        custom: &CustomData,
    ) -> Result<RecordBatch, Box<dyn std::error::Error>> {
        let type_name = custom.data.type_name();
        let data_type_json = custom
            .data_type
            .to_persistence_json()
            .map_err(|e| format!("Failed to serialize data_type for persistence: {e}"))?;
        let dt_meta = custom.data_type.metadata_string_map();
        let items: [Arc<dyn CustomDataTrait>; 1] = [Arc::clone(&custom.data)];

        let batch = encode_custom_to_arrow(type_name, &items)
            .map_err(|e| format!("Failed to encode custom data: {e}"))?
            .ok_or_else(|| {
                format!("Custom data type \"{type_name}\" is not registered for Arrow")
            })?;

        let batch = augment_batch_with_data_type_column(
            &batch,
            &data_type_json,
            type_name,
            dt_meta.as_ref(),
        )
        .map_err(|e| e.to_string())?;
        Ok(batch)
    }

    fn schema_with_delta_staging_columns(schema: &Schema) -> Schema {
        let mut fields = schema
            .fields()
            .iter()
            .map(|field| {
                Arc::new(Field::new(
                    field.name().clone(),
                    field.data_type().clone(),
                    field.is_nullable(),
                ))
            })
            .collect::<Vec<_>>();

        if schema.index_of(NAUTILUS_ARROW_METADATA_ID_COLUMN).is_err() {
            fields.push(Arc::new(Field::new(
                NAUTILUS_ARROW_METADATA_ID_COLUMN,
                staged_metadata_data_type(),
                false,
            )));
        }

        if schema
            .index_of(NAUTILUS_ARROW_METADATA_JSON_COLUMN)
            .is_err()
        {
            fields.push(Arc::new(Field::new(
                NAUTILUS_ARROW_METADATA_JSON_COLUMN,
                staged_metadata_data_type(),
                false,
            )));
        }

        Schema::new(fields)
    }

    /// Flushes buffered bytes of every open file to disk.
    ///
    /// This is called automatically based on `flush_interval_ms` if configured, but can also
    /// be called manually by the client. Files stay open, so flushing never starts a new file.
    pub fn flush(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let paths = self.writers.keys().cloned().collect::<Vec<_>>();

        for path in paths {
            if let Some(file) = self.writers.get_mut(&path)
                && let Err(e) = file.flush()
            {
                self.abandon_file(&path);
                return Err(e.into());
            }
        }

        self.last_flush_ns = self.clock.timestamp_ns();

        if let Some(error) = self.pending_write_error.take() {
            return Err(error.into());
        }

        Ok(())
    }

    /// Seals every open file so its complete stream is visible as a `.feather` file, including
    /// the newest rows a promotion seal kept staged.
    ///
    /// Writes after sealing open new files.
    pub fn seal(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.seal_each(Self::seal_file)
    }

    /// Seals every open file for promotion, except its newest rows: the rows at its last
    /// `ts_init` while nothing follows them.
    ///
    /// A later write can share their `ts_init`, and the catalog refuses a file whose `ts_init`
    /// range touches a promoted one, so the newest rows open the next file (`hold_newest`), and a
    /// file holding nothing else stays open. Rows of one `ts_init` thus stay in one file while a
    /// staged type's `ts_init` does not decrease. A writer that does not hold them
    /// (`Self::with_hold_newest`) seals every file whole.
    pub(crate) fn seal_for_promotion(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.seal_each(|writer, path| {
            let Some(file) = writer.writers.get_mut(path) else {
                return Ok(());
            };

            match (&file.newest, file.has_older_rows) {
                (None, _) => writer.seal_file(path),
                (Some(_), true) => writer.hold_newest(path),
                (Some(_), false) => {
                    if let Err(e) = file.flush_and_sync() {
                        writer.abandon_file(path);
                        return Err(e.into());
                    }

                    Ok(())
                }
            }
        })
    }

    fn seal_each(
        &mut self,
        mut seal: impl FnMut(&mut Self, &FileWriterPath) -> Result<(), Box<dyn std::error::Error>>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let paths = self.writers.keys().cloned().collect::<Vec<_>>();
        let mut first_error = None;

        for path in paths {
            if let Err(e) = seal(self, &path) {
                log::error!("Failed to seal Feather file {}: {e}", path.path.display());
                first_error.get_or_insert(e);
            }
        }

        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    // Seals the file at `path` without its newest rows, which open the next file. They are copied
    // to a durable held file named after it, then cut off it, and the copy becomes the next file
    // before the file is sealed, so a crash in between leaves the rows in one of the two
    // (`recover_held_copy`).
    fn hold_newest(&mut self, path: &FileWriterPath) -> Result<(), Box<dyn std::error::Error>> {
        // A file holding some of its newest rows writes the rest, so it holds all of them or none
        if let Some(file) = self.writers.get_mut(path)
            && file
                .newest
                .as_ref()
                .is_some_and(|newest| newest.offset.is_some())
            && let Err(e) = file.flush()
        {
            self.abandon_file(path);
            return Err(e.into());
        }

        let Some(file) = self.writers.get(path) else {
            return Ok(());
        };
        let (Some(ts_init), Some(_)) = (file.last_ts_init, &file.newest) else {
            return self.seal_file(path);
        };

        let next = self.reserve_writer_path(path.data_type.clone());
        let held = self.writers[path].copy_newest(&next.path, &self.rotation_config)?;
        self.finish_hold(path, next, held, ts_init)
    }

    fn finish_hold(
        &mut self,
        owner: &FileWriterPath,
        mut next: FileWriterPath,
        mut held: FeatherFile,
        ts_init: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let result = self
            .writers
            .get_mut(owner)
            .expect("the held copy has an open owner")
            .cut_newest()
            .and_then(|()| self.install_held_copy(&mut next, &mut held));
        if let Err(e) = result {
            drop(held);
            self.abandon_file(owner);
            return Err(e);
        }

        self.writers.insert(next.clone(), held);
        self.scheduled_rotation_due(&next, ts_init);
        self.seal_file(owner)
    }

    fn install_held_copy(
        &mut self,
        next: &mut FileWriterPath,
        held: &mut FeatherFile,
    ) -> Result<(), Box<dyn std::error::Error>> {
        loop {
            match held.move_to_partial_path() {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    *next = self.reserve_writer_path(next.data_type.clone());
                    held.path.clone_from(&next.path);
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Seals all open files and reports any write error recorded since the last flush.
    ///
    /// Writes after closing open new files.
    pub fn close(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.seal()?;

        if let Some(error) = self.pending_write_error.take() {
            return Err(error.into());
        }

        Ok(())
    }

    /// Returns whether the writer has been closed (all writers cleared).
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.writers.is_empty()
    }

    /// Returns the current file size and path of each open file, keyed by the type it stages.
    #[must_use]
    pub fn get_current_file_info(&self) -> HashMap<CatalogDataType, (u64, String)> {
        self.writers
            .iter()
            .map(|(path, file)| {
                (
                    path.data_type.clone(),
                    (file.size(), path.path.display().to_string()),
                )
            })
            .collect()
    }

    /// Returns the next rotation time of the file staging `data_type`, if set.
    ///
    /// Each instrument class stages its own file, so pass [`CatalogDataType::Instrument`].
    #[must_use]
    pub fn get_next_rotation_time(&self, data_type: &CatalogDataType) -> Option<UnixNanos> {
        self.next_rotation_times
            .iter()
            .find(|(path, _)| path.data_type == *data_type)
            .map(|(_, &next)| next)
    }

    /// Determines whether a family can be written before row-level identifier checks.
    fn should_write_family(&self, family: &CatalogDataType) -> bool {
        self.included_types
            .as_ref()
            .is_none_or(|included| included.contains(family))
            && self
                .record_filter
                .as_ref()
                .is_none_or(|filter| filter.contains(family))
    }

    fn should_write_record(&self, data_type: &CatalogDataType, identifier: Option<&str>) -> bool {
        self.included_types
            .as_ref()
            .is_none_or(|included| included.contains(&catalog_family(data_type)))
            && self
                .record_filter
                .as_ref()
                .is_none_or(|filter| filter.allows(data_type, identifier))
    }

    fn reserve_writer_path(&mut self, data_type: CatalogDataType) -> FileWriterPath {
        let now = self.clock.timestamp_ns();
        let (timestamp, first_sequence) = self
            .path_sequences
            .get(&data_type)
            .copied()
            .filter(|(timestamp, _)| *timestamp >= now)
            .unwrap_or((now, 0));

        for sequence in first_sequence.. {
            let path = self.build_writer_path(&data_type, timestamp, sequence);

            // Files left by an earlier writer in the same directory keep their names
            if path.exists()
                || path.with_extension(FEATHER_PARTIAL_EXTENSION).exists()
                || path.with_extension(FEATHER_REFUSED_EXTENSION).exists()
                || path.with_extension(FEATHER_HELD_EXTENSION).exists()
            {
                continue;
            }

            self.path_sequences
                .insert(data_type.clone(), (timestamp, sequence + 1));
            return FileWriterPath { path, data_type };
        }

        unreachable!("unbounded writer path sequence exhausted")
    }

    fn build_writer_path(
        &self,
        data_type: &CatalogDataType,
        timestamp: UnixNanos,
        sequence: u64,
    ) -> PathBuf {
        let (directory, file_stem) = match data_type {
            CatalogDataType::Data(NautilusDataType::Custom { type_name }) => (
                self.directory.join("data").join("custom").join(type_name),
                Cow::Borrowed(type_name.as_str()),
            ),
            CatalogDataType::Data(data_type) => {
                let prefix = data_path_prefix(data_type);
                (self.directory.join(prefix.as_ref()), prefix)
            }
            CatalogDataType::Record(record_type) => {
                let prefix = record_path_prefix(record_type);
                (self.directory.join(prefix.as_ref()), prefix)
            }
            CatalogDataType::Instrument(class) => {
                let prefix = data_path_prefix(&NautilusDataType::Instrument);
                (
                    self.directory
                        .join(prefix.as_ref())
                        .join(instrument_path_prefix(class)),
                    prefix,
                )
            }
        };

        directory.join(Self::timestamped_feather_file_name(
            &file_stem, timestamp, sequence,
        ))
    }

    fn timestamped_feather_file_name(stem: &str, timestamp: UnixNanos, sequence: u64) -> String {
        if sequence == 0 {
            format!("{stem}_{timestamp}.{FEATHER_EXTENSION}")
        } else {
            format!("{stem}_{timestamp}-{sequence}.{FEATHER_EXTENSION}")
        }
    }

    /// Returns the open file of a custom type, or reserves `data/custom/{type_name}/` for it.
    fn get_writer_path_custom(
        &mut self,
        type_name: &str,
    ) -> Result<FileWriterPath, Box<dyn std::error::Error>> {
        let data_type = CatalogDataType::from(NautilusDataType::Custom {
            type_name: type_name.to_string(),
        });

        if let Some(existing) = self.writers.keys().find(|path| path.data_type == data_type) {
            return Ok(existing.clone());
        }

        if let Some(schema) = get_arrow_schema(type_name) {
            validate_custom_catalog_schema(type_name, &schema)?;
        }

        Ok(self.reserve_writer_path(data_type))
    }

    /// Returns the open file staging `data_type`, or reserves a new one.
    fn get_writer_path(&mut self, data_type: CatalogDataType) -> FileWriterPath {
        if let Some(existing) = self.writers.keys().find(|path| path.data_type == data_type) {
            return existing.clone();
        }

        self.reserve_writer_path(data_type)
    }

    /// Writes a Data enum value to the appropriate writer.
    ///
    /// This is a convenience method that routes the Data enum to the appropriate
    /// typed write method.
    pub fn write_data(&mut self, data: Data) -> Result<(), Box<dyn std::error::Error>> {
        match data {
            Data::Instrument(instrument) => self.write(*instrument),
            Data::Quote(quote) => self.write(quote),
            Data::Trade(trade) => self.write(trade),
            Data::Bar(bar) => self.write(bar),
            Data::BookDelta(delta) => self.write(delta),
            Data::BookDepth(depth) => self.write(*depth),
            Data::IndexPrice(price) => self.write(price),
            Data::MarkPrice(price) => self.write(price),
            Data::FundingRate(funding) => self.write(funding),
            Data::InstrumentStatus(status) => self.write(status),
            Data::OptionGreeks(greeks) => self.write(greeks),
            Data::InstrumentClose(close) => self.write(close),
            Data::Custom(custom) => self.write_custom_data(&custom),
            Data::BookDeltas(deltas_api) => {
                // Batch write so chunk_metadata can skip a leading BookAction::Clear sentinel
                self.write_batch(deltas_api.deltas.clone())
            }
            #[cfg(feature = "defi")]
            Data::Defi(_) => Err("Unsupported DeFi data variant for feather writes".into()),
            #[cfg(not(feature = "defi"))]
            #[allow(
                unreachable_patterns,
                reason = "DeFi variants can exist without this crate's defi feature"
            )]
            _ => Err("Unsupported DeFi data variant for feather writes".into()),
        }
    }

    /// Writes mixed data as typed Arrow batches.
    ///
    /// # Panics
    ///
    /// Panics if the built-in data batch dispatch becomes non-exhaustive.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the public writer API accepts ownership of each submitted data batch"
    )]
    pub fn write_data_batch(&mut self, data: Vec<Data>) -> Result<(), Box<dyn std::error::Error>> {
        for batch in DataBatch::from_data_vec_grouped(&data)? {
            match &batch {
                DataBatch::Custom(data) => {
                    for custom in data.as_ref() {
                        self.write_custom_data(custom)?;
                    }
                }
                batch => write_builtin_data_batch(self, batch)
                    .expect("built-in data batch dispatch is exhaustive")?,
            }
        }

        Ok(())
    }

    /// Writes supported message bus value.
    pub fn write_any_message(
        &mut self,
        message: &dyn Any,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(command) = Self::write_command(message) else {
            return Ok(false);
        };

        if let Err(e) = command(self) {
            self.record_write_error(e.to_string());
            return Err(e);
        }

        Ok(true)
    }

    pub(crate) fn record_write_error(&mut self, error: String) {
        self.pending_write_error.get_or_insert(error);
    }

    pub(crate) fn write_command(message: &dyn Any) -> Option<FeatherWriteCommand> {
        macro_rules! try_write {
            ($message:expr, $type:ty) => {
                if let Some(value) = $message.downcast_ref::<$type>() {
                    let value = value.clone();
                    return Some(Box::new(move |writer| writer.write(value)));
                }
            };
        }

        try_write!(message, QuoteTick);
        try_write!(message, TradeTick);
        try_write!(message, Bar);
        try_write!(message, OrderBookDelta);
        try_write!(message, OrderBookDepth);
        try_write!(message, IndexPriceUpdate);
        try_write!(message, MarkPriceUpdate);
        try_write!(message, FundingRateUpdate);
        try_write!(message, InstrumentStatus);
        try_write!(message, OptionGreeks);
        try_write!(message, InstrumentClose);
        try_write!(message, InstrumentAny);
        try_write!(message, AccountState);
        try_write!(message, OrderInitialized);
        try_write!(message, OrderDenied);
        try_write!(message, OrderEmulated);
        try_write!(message, OrderSubmitted);
        try_write!(message, OrderAccepted);
        try_write!(message, OrderRejected);
        try_write!(message, OrderPendingCancel);
        try_write!(message, OrderCanceled);
        try_write!(message, OrderCancelDenied);
        try_write!(message, OrderCancelRejected);
        try_write!(message, OrderExpired);
        try_write!(message, OrderTriggered);
        try_write!(message, OrderPendingUpdate);
        try_write!(message, OrderReleased);
        try_write!(message, OrderModifyDenied);
        try_write!(message, OrderModifyRejected);
        try_write!(message, OrderUpdated);
        try_write!(message, OrderFilled);
        try_write!(message, OrderFillVoided);
        try_write!(message, PositionOpened);
        try_write!(message, PositionChanged);
        try_write!(message, PositionClosed);
        try_write!(message, PositionAdjusted);
        try_write!(message, OrderSnapshot);
        try_write!(message, PositionSnapshot);
        try_write!(message, OrderStatusReport);
        try_write!(message, FillReport);
        try_write!(message, PositionStatusReport);
        try_write!(message, ExecutionMassStatus);

        if let Some(greeks) = message.downcast_ref::<GreeksData>() {
            ensure_custom_data_registered::<GreeksData>();

            let data_type = CustomDataType::new(
                GreeksData::type_name_static(),
                None,
                Some(greeks.instrument_id.to_string()),
            );

            let custom = CustomData::new(Arc::new(greeks.clone()), data_type);
            return Some(Box::new(move |writer| writer.write_custom_data(&custom)));
        }

        if let Some(portfolio) = message.downcast_ref::<PortfolioGreeks>() {
            ensure_custom_data_registered::<PortfolioGreeks>();
            let custom = CustomData::from_arc(Arc::new(portfolio.clone()));
            return Some(Box::new(move |writer| writer.write_custom_data(&custom)));
        }

        if let Some(deltas) = message.downcast_ref::<OrderBookDeltas>() {
            let deltas = deltas.deltas.clone();
            return Some(Box::new(move |writer| writer.write_batch(deltas)));
        }

        if let Some(data) = message.downcast_ref::<Data>() {
            let data = data.clone();
            return Some(Box::new(move |writer| writer.write_data(data)));
        }

        if let Some(custom) = message.downcast_ref::<CustomData>() {
            let custom = custom.clone();
            return Some(Box::new(move |writer| {
                writer.write_data(Data::Custom(custom))
            }));
        }

        if let Some(event) = message.downcast_ref::<OrderEventAny>() {
            let event = event.clone();
            return Some(Box::new(move |writer| writer.write_order_event(&event)));
        }

        if let Some(event) = message.downcast_ref::<PositionEvent>() {
            let event = event.clone();
            return Some(Box::new(move |writer| writer.write_position_event(&event)));
        }

        None
    }

    fn write_order_event(
        &mut self,
        event: &OrderEventAny,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match event {
            OrderEventAny::Initialized(event) => self.write(event.clone()),
            OrderEventAny::Denied(event) => self.write(*event),
            OrderEventAny::Emulated(event) => self.write(*event),
            OrderEventAny::Released(event) => self.write(*event),
            OrderEventAny::Submitted(event) => self.write(*event),
            OrderEventAny::Accepted(event) => self.write(*event),
            OrderEventAny::Rejected(event) => self.write(*event),
            OrderEventAny::Canceled(event) => self.write(*event),
            OrderEventAny::Expired(event) => self.write(*event),
            OrderEventAny::Triggered(event) => self.write(*event),
            OrderEventAny::PendingUpdate(event) => self.write(*event),
            OrderEventAny::PendingCancel(event) => self.write(*event),
            OrderEventAny::ModifyDenied(event) => self.write(*event),
            OrderEventAny::ModifyRejected(event) => self.write(*event),
            OrderEventAny::CancelDenied(event) => self.write(*event),
            OrderEventAny::CancelRejected(event) => self.write(*event),
            OrderEventAny::Updated(event) => self.write(*event),
            OrderEventAny::Filled(event) => self.write(event.clone()),
            OrderEventAny::FillVoided(event) => self.write(event.clone()),
        }
    }

    fn write_position_event(
        &mut self,
        event: &PositionEvent,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match event {
            PositionEvent::PositionOpened(event) => self.write(event.clone()),
            PositionEvent::PositionChanged(event) => self.write(event.clone()),
            PositionEvent::PositionClosed(event) => self.write(event.clone()),
            PositionEvent::PositionAdjusted(event) => self.write(*event),
        }
    }

    /// Writes a single custom data value (catalog layout: `data/custom/{type_name}[/{identifier}]`).
    fn write_custom_data(&mut self, custom: &CustomData) -> Result<(), Box<dyn std::error::Error>> {
        // Filter before encoding: excluded types may have no Arrow encoding
        if !self.should_write_custom(custom.data.type_name(), custom.data_type.identifier()) {
            return Ok(());
        }

        let batch = Self::encode_custom_to_batch(custom)?;
        self.write_custom_batch(custom, batch)
    }

    pub(crate) fn write_custom_batch(
        &mut self,
        custom: &CustomData,
        mut batch: RecordBatch,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let type_name = custom.data.type_name();
        let identifier = custom.data_type.identifier().map(String::from);

        if !self.should_write_custom(type_name, identifier.as_deref()) {
            return Ok(());
        }

        let path = self.get_writer_path_custom(type_name)?;
        if !self.writers.contains_key(&path) {
            self.create_custom_writer(path.clone(), type_name)?;
        }

        let metadata_row = arrow_metadata_row(batch.schema().metadata(), batch.schema().fields())?;
        batch = record_batch_with_identifier_column(batch, custom.data_type.identifier())?;
        batch =
            record_batch_with_delta_staged_metadata(&batch, std::slice::from_ref(&metadata_row))?;

        self.stage_batch_writes(path, std::slice::from_ref(&batch))?;
        self.flush_if_due()
    }

    pub(crate) fn should_write_custom(&self, type_name: &str, identifier: Option<&str>) -> bool {
        self.should_write_record(
            &CatalogDataType::from(NautilusDataType::Custom {
                type_name: type_name.to_string(),
            }),
            identifier,
        )
    }

    /// Writes an instrument to the appropriate writer.
    ///
    /// Each instrument class stages its own file, and every row carries its instrument ID.
    pub fn write_instrument(
        &mut self,
        instrument: InstrumentAny,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.write(instrument)
    }

    /// Subscribes to all messages on the message bus (pattern "*").
    ///
    /// This will automatically write all supported data types that are published
    /// on the message bus to the feather files.
    ///
    /// The writer must be wrapped in `Rc<RefCell<>>` to be shareable with the message bus handler.
    ///
    /// Note: Writes are synchronous local file appends.
    pub fn subscribe_to_message_bus(
        writer: Rc<RefCell<Self>>,
    ) -> Result<StreamingSinkSubscription, Box<dyn std::error::Error>> {
        let sink: StreamingDataSink = Box::new(writer);
        Ok(StreamingSinkSubscription::subscribe(
            Rc::new(RefCell::new(sink)),
            None,
        ))
    }

    /// Unsubscribes from message bus.
    pub fn unsubscribe_from_message_bus(handler: &StreamingSinkSubscription) {
        handler.unsubscribe();
    }
}

impl Debug for FeatherWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(FeatherWriter))
            .finish_non_exhaustive()
    }
}

/// Drop contract: seals open files so their streams stay readable and promotable.
///
/// Errors are logged, never raised. Call [`FeatherWriter::close`] for deterministic sealing.
impl Drop for FeatherWriter {
    fn drop(&mut self) {
        if !self.writers.is_empty() {
            let _ = self.seal();
        }
    }
}

impl StreamingSink for FeatherWriter {
    fn write_data(&mut self, data: Data) -> anyhow::Result<()> {
        Self::write_data(self, data).map_err(feather_error)
    }

    fn write_batch(&mut self, data: Vec<Data>) -> anyhow::Result<()> {
        Self::write_data_batch(self, data).map_err(feather_error)
    }

    fn write_any(&mut self, message: &dyn Any) -> anyhow::Result<bool> {
        self.write_any_message(message).map_err(feather_error)
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        Self::flush(self).map_err(feather_error)
    }

    fn close(&mut self) -> anyhow::Result<()> {
        Self::close(self).map_err(feather_error)
    }
}

impl StreamingSink for Rc<RefCell<FeatherWriter>> {
    fn write_data(&mut self, data: Data) -> anyhow::Result<()> {
        StreamingSink::write_data(&mut *self.borrow_mut(), data)
    }

    fn write_batch(&mut self, data: Vec<Data>) -> anyhow::Result<()> {
        StreamingSink::write_batch(&mut *self.borrow_mut(), data)
    }

    fn write_any(&mut self, message: &dyn Any) -> anyhow::Result<bool> {
        StreamingSink::write_any(&mut *self.borrow_mut(), message)
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        StreamingSink::flush(&mut *self.borrow_mut())
    }

    fn close(&mut self) -> anyhow::Result<()> {
        StreamingSink::close(&mut *self.borrow_mut())
    }
}

// Splits `batch` into its rows before `ts_init`, its largest, and its rows at it
fn split_at_ts_init(
    batch: &RecordBatch,
    ts_init: u64,
) -> anyhow::Result<(RecordBatch, RecordBatch)> {
    let column = batch
        .column_by_name("ts_init")
        .and_then(|column| U64ColumnRef::try_from_array(column.as_ref()))
        .ok_or_else(|| anyhow::anyhow!("ts_init column not found"))?;
    let at_ts_init = (0..column.len())
        .map(|row| Some(column.value(row) == Some(ts_init)))
        .collect::<BooleanArray>();

    Ok((
        filter_record_batch(batch, &not(&at_ts_init)?)?,
        filter_record_batch(batch, &at_ts_init)?,
    ))
}

/// Seals every abandoned `.feather.partial` file under `directory`, and resolves every abandoned
/// `.feather.held` copy (`recover_held_copy`).
///
/// A writer locks each file until it seals it, so a file that recovery can lock was left by a
/// writer that crashed, was killed, or released it after a failed write or seal. Recovery keeps the
/// complete record batches, drops any bytes after them with a warning, and renames the file to
/// `.feather`. It removes a file with no complete record batch and leaves an empty one, which a new
/// writer may not have locked yet. A read error other than a write cut short leaves the file for a
/// later pass. Failures are logged per file, so callers still read the sealed files.
pub(crate) fn recover_partial_feather_files(directory: &Path) {
    let partial_suffix = format!(".{FEATHER_PARTIAL_EXTENSION}");
    let held_suffix = format!(".{FEATHER_HELD_EXTENSION}");
    let mut directories = vec![directory.to_path_buf()];

    while let Some(directory) = directories.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                log::warn!(
                    "Failed to list {} for partial Feather files: {e}",
                    directory.display()
                );
                continue;
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();

            if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                directories.push(path);
            } else {
                recover_staged_entry(&entry, &path, &partial_suffix, &held_suffix);
            }
        }
    }
}

fn recover_staged_entry(
    entry: &fs::DirEntry,
    path: &Path,
    partial_suffix: &str,
    held_suffix: &str,
) {
    let name = path.to_string_lossy();
    let partial_path = if name.ends_with(partial_suffix) {
        // Directory entries provide metadata without opening a reservation on Windows
        if is_empty_partial(entry) {
            return;
        }

        Cow::Borrowed(path)
    } else if name.ends_with(held_suffix) {
        Cow::Owned(
            path.with_extension("")
                .with_extension(FEATHER_PARTIAL_EXTENSION),
        )
    } else {
        return;
    };

    if let Err(e) = recover_partial_feather_file(&partial_path) {
        log::warn!("Failed to recover Feather file {}: {e}", path.display());
    }
}

fn is_empty_partial(entry: &fs::DirEntry) -> bool {
    if !is_empty_file_entry(entry) {
        return false;
    }

    #[cfg(windows)]
    {
        // The enumeration may predate the writer's last flush
        let path = entry.path();
        let name = entry.file_name();
        path.parent()
            .and_then(|directory| fs::read_dir(directory).ok())
            .and_then(|entries| {
                entries
                    .flatten()
                    .find(|current| current.file_name() == name)
            })
            .is_some_and(|current| is_empty_file_entry(&current))
    }

    #[cfg(not(windows))]
    {
        true
    }
}

fn is_empty_file_entry(entry: &fs::DirEntry) -> bool {
    entry
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() == 0)
}

// Recovers a file its writer released after a failure, so its complete batches stay promotable
fn recover_released_feather_file(partial_path: &Path) -> Option<PathBuf> {
    match recover_partial_feather_file(partial_path) {
        Ok(adopted) => adopted,
        Err(e) => {
            log::error!(
                "Failed to recover Feather file {}: {e}",
                partial_path.display()
            );
            None
        }
    }
}

// Resolves a copy while holding both files so the owner cannot be sealed independently.
fn recover_held_copy(
    partial_path: &Path,
    owner: Option<&File>,
    held_path: &Path,
    held: &File,
) -> anyhow::Result<Option<PathBuf>> {
    let sealed = partial_path.with_extension("");

    let Some((held_ts_init, _)) = complete_ts_init_range(held)? else {
        // A live writer can create an empty copy before it locks it
        if held.metadata()?.len() != 0 {
            fs::remove_file(held_path)?;
            log::warn!(
                "Removed Feather file {} with no complete record batch",
                held_path.display()
            );
        }

        seal_partial_feather_file(partial_path, owner)?;
        return Ok(None);
    };

    let owner_range = if let Some(file) = owner {
        complete_ts_init_range(file)?
    } else {
        match File::open(&sealed) {
            Ok(file) => complete_ts_init_range(&file)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        }
    };

    if owner_range.is_some_and(|(_, last)| last == held_ts_init) {
        fs::remove_file(held_path)?;
        log::warn!(
            "Removed Feather file {}, whose rows {} holds",
            held_path.display(),
            sealed.display()
        );
        seal_partial_feather_file(partial_path, owner)?;
        return Ok(None);
    }

    let stem = sealed.file_stem().unwrap_or_default().to_string_lossy();
    let adopted = sealed.with_file_name(format!("{stem}-held.{FEATHER_PARTIAL_EXTENSION}"));

    anyhow::ensure!(
        !adopted.try_exists()? && !adopted.with_extension("").try_exists()?,
        "Feather file {} cannot be recovered as the existing {}",
        held_path.display(),
        adopted.display(),
    );

    fs::rename(held_path, &adopted)?;
    seal_partial_feather_file(partial_path, owner)?;
    seal_partial_feather_file(&adopted, Some(held))?;
    Ok(Some(adopted.with_extension("")))
}

// The `ts_init` range of a staged file's complete batches, ignoring a write cut short
fn complete_ts_init_range(file: &File) -> anyhow::Result<Option<(u64, u64)>> {
    if file.metadata()?.len() == 0 {
        return Ok(None);
    }

    let input = FeatherRecoveryReader(BufReader::new(file));
    let reader = match StreamReader::try_new(input, None) {
        Ok(reader) => reader,
        Err(e) if is_cut_short(&e) => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    let mut range: Option<(u64, u64)> = None;

    for batch in reader {
        let batch = match batch {
            Ok(batch) => batch,
            Err(e) if is_cut_short(&e) => break,
            Err(e) => return Err(e.into()),
        };

        let (first, last) = record_batch_ts_init_range(std::slice::from_ref(&batch))?;
        range = Some(range.map_or((first, last), |(start, end)| {
            (start.min(first), end.max(last))
        }));
    }

    Ok(range)
}

// Only a write cut short ends a stream inside a message
fn is_cut_short(e: &ArrowError) -> bool {
    matches!(e, ArrowError::IoError(_, source) if source.kind() == io::ErrorKind::UnexpectedEof)
}

// Opens and locks a staged file, or returns `None` when it is missing or its writer holds it
fn lock_abandoned_file(path: &Path) -> anyhow::Result<Option<File>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    anyhow::ensure!(
        metadata.is_file(),
        "Partial Feather path must be a regular file: {}",
        path.display(),
    );

    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    lock_recovery_file(file, path)
}

fn lock_recovery_file(file: File, path: &Path) -> anyhow::Result<Option<File>> {
    #[cfg(not(unix))]
    let _ = path;

    match file.try_lock() {
        Ok(()) => {
            #[cfg(unix)]
            if !path_matches_file(&file, path)? {
                return Ok(None);
            }

            Ok(Some(file))
        }
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

// Another recovery can remove the pathname between opening and locking the file
#[cfg(unix)]
fn path_matches_file(file: &File, path: &Path) -> io::Result<bool> {
    let locked = file.metadata()?;

    let current = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };

    Ok(locked.dev() == current.dev() && locked.ino() == current.ino())
}

fn recover_partial_feather_file(partial_path: &Path) -> anyhow::Result<Option<PathBuf>> {
    let held_path = partial_path
        .with_extension("")
        .with_extension(FEATHER_HELD_EXTENSION);

    // Acquire the locks in writer order before resolving a pair
    let owner = lock_abandoned_file(partial_path)?;
    if owner.is_none() && partial_path.try_exists()? {
        return Ok(None);
    }

    match lock_abandoned_file(&held_path)? {
        Some(held) if held_path.try_exists()? => {
            if owner.is_none() && partial_path.try_exists()? {
                return Ok(None);
            }

            recover_held_copy(partial_path, owner.as_ref(), &held_path, &held)
        }
        _ if held_path.try_exists()? => Ok(None),
        _ => {
            seal_partial_feather_file(partial_path, owner.as_ref())?;
            Ok(None)
        }
    }
}

fn seal_partial_feather_file(partial_path: &Path, file: Option<&File>) -> anyhow::Result<()> {
    let Some(mut file) = file else {
        return Ok(());
    };

    let len = file.metadata()?.len();

    // A writer renames its file before unlocking it, and a new file stays empty until its writer
    // locks it, so recovery leaves a missing or empty file alone
    if !partial_path.try_exists()? || len == 0 {
        return Ok(());
    }

    let mut batches = 0;
    let mut complete_len = 0;
    let mut tail_error = None;

    file.rewind()?;
    let input = FeatherRecoveryReader(BufReader::new(file));
    match StreamReader::try_new(input, None) {
        Ok(mut reader) => loop {
            match reader.next() {
                Some(Ok(_)) => {
                    batches += 1;
                    complete_len = reader.get_mut().0.stream_position()?;
                }
                Some(Err(e)) => {
                    tail_error = Some(e);
                    break;
                }
                None => break,
            }
        },
        Err(e) => tail_error = Some(e),
    }

    // Any read error other than a write cut short could hide complete batches after it, so the
    // file waits for a later pass.
    if let Some(e) = tail_error.take_if(|e| !is_cut_short(e)) {
        return Err(e.into());
    }

    let cause = tail_error.map_or_else(String::new, |e| format!(": {e}"));

    if batches == 0 {
        fs::remove_file(partial_path)?;

        log::warn!(
            "Removed Feather file {} with no complete record batch{cause}",
            partial_path.display()
        );
        return Ok(());
    }

    let dropped = len.saturating_sub(complete_len);

    // Arrow C++ rejects trailing bytes that form no message, and EOF at a message boundary ends a
    // valid stream, so the file ends at its last complete batch
    if dropped > 0 {
        file.set_len(complete_len)?;
    }

    file.sync_all()?;

    let sealed_path = partial_path.with_extension("");
    fs::rename(partial_path, &sealed_path)?;

    let tail = if dropped == 0 {
        String::new()
    } else {
        format!(", dropped {dropped} trailing byte(s){cause}")
    };

    log::warn!(
        "Recovered {batches} record batch(es) into Feather file {}{tail}",
        sealed_path.display()
    );
    Ok(())
}

struct FeatherRecoveryReader<'a>(BufReader<&'a File>);

impl Read for FeatherRecoveryReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.0.read(buf)?;

        // Arrow handles EOF at a message boundary and propagates I/O errors within a message
        if read == 0 && !buf.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }

        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, atomic::Ordering};

    use nautilus_common::{clock::VirtualClock, live::LiveClock};
    #[cfg(target_os = "linux")]
    use nautilus_model::data::HasTsInit;
    use nautilus_model::{
        custom_data,
        data::{Data, NautilusRecordType, QuoteTick, TradeTick},
        enums::AggressorSide,
        identifiers::{InstrumentId, TradeId},
        types::{ERROR_PRICE, Price, Quantity},
    };
    use nautilus_serialization::arrow::{
        ArrowSchemaProvider, DecodeDataFromRecordBatch, EncodeToRecordBatch,
    };
    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;
    use crate::{
        common::datafusion::identifiers_from_record_batches,
        writer::materializer::restore_staged_record_batches,
    };

    fn feather_files(directory: &Path, extension: &str) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut stack = vec![directory.to_path_buf()];

        while let Some(path) = stack.pop() {
            for entry in fs::read_dir(&path).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.to_string_lossy().ends_with(&format!(".{extension}")) {
                    files.push(path);
                }
            }
        }

        files.sort();
        files
    }

    // Reads a type's file and splits it into batches that each carry their rows' metadata
    fn read_feather_batches(path: &Path) -> Vec<RecordBatch> {
        StreamReader::try_new(File::open(path).unwrap(), None)
            .unwrap()
            .map(Result::unwrap)
            .flat_map(|batch| restore_staged_record_batches(batch).unwrap())
            .collect()
    }

    fn read_quotes(path: &Path) -> Vec<Data> {
        read_feather_batches(path)
            .into_iter()
            .flat_map(|batch| {
                let metadata = batch.schema().metadata().into();
                QuoteTick::decode_data_batch(&metadata, batch).unwrap()
            })
            .collect()
    }

    fn quote_at(ts: u64) -> QuoteTick {
        quote_for("AUD/USD.SIM", ts)
    }

    fn quote_for(instrument_id: &str, ts: u64) -> QuoteTick {
        QuoteTick::new(
            InstrumentId::from(instrument_id),
            Price::from("1.0"),
            Price::from("1.1"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    }

    fn quotes_at(timestamps: &[u64]) -> Vec<Data> {
        timestamps
            .iter()
            .map(|&ts| Data::from(quote_at(ts)))
            .collect()
    }

    // Seals one flushed batch per quote, then reopens the stream as a partial file whose writer
    // exited before sealing it
    fn write_partial_file(directory: &Path, timestamps: &[u64]) -> PathBuf {
        let mut writer = FeatherWriter::new(
            directory.to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            Some(0),
        );

        for &ts in timestamps {
            writer.write(quote_at(ts)).unwrap();
            writer.flush().unwrap();
        }

        writer.close().unwrap();

        let sealed = feather_files(directory, FEATHER_EXTENSION).remove(0);
        let partial = sealed.with_extension(FEATHER_PARTIAL_EXTENSION);
        fs::rename(&sealed, &partial).unwrap();
        partial
    }

    const TORN_TAIL: &str = ": Io error: unexpected end of file";

    static RECOVERY_LOGS: RecoveryLogCapture = RecoveryLogCapture(Mutex::new(Vec::new()));

    // The logger is process-global, so only warnings naming `directory` belong to the caller
    fn recover_with_warnings(directory: &Path) -> Vec<String> {
        let _ = log::set_logger(&RECOVERY_LOGS);
        log::set_max_level(log::LevelFilter::Warn);

        recover_partial_feather_files(directory);

        let directory = directory.display().to_string();
        RECOVERY_LOGS
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(level, message)| *level == log::Level::Warn && message.contains(&directory))
            .map(|(_, message)| message.clone())
            .collect()
    }

    struct RecoveryLogCapture(Mutex<Vec<(log::Level, String)>>);

    impl log::Log for RecoveryLogCapture {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.target() == "nautilus_persistence::writer::feather"
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                self.0
                    .lock()
                    .unwrap()
                    .push((record.level(), record.args().to_string()));
            }
        }

        fn flush(&self) {}
    }

    #[rstest]
    fn test_subscription_receives_typed_quotes_and_unsubscribes() {
        use nautilus_common::msgbus::{MStr, publish_quote};

        let temp_dir = TempDir::new().unwrap();

        let writer = Rc::new(RefCell::new(FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            Some(0),
        )));

        let quote = QuoteTick::new(
            InstrumentId::from("AUD/USD.SIM"),
            Price::from("1.0"),
            Price::from("1.1"),
            Quantity::from("2"),
            Quantity::from("3"),
            4.into(),
            5.into(),
        );
        let handler = FeatherWriter::subscribe_to_message_bus(writer.clone()).unwrap();
        publish_quote(MStr::topic("data.quotes.AUD/USD.SIM").unwrap(), &quote);
        FeatherWriter::unsubscribe_from_message_bus(&handler);
        publish_quote(MStr::topic("data.quotes.AUD/USD.SIM").unwrap(), &quote);
        writer.borrow_mut().close().unwrap();

        let rows = feather_files(temp_dir.path(), FEATHER_EXTENSION)
            .iter()
            .flat_map(|path| read_feather_batches(path))
            .map(|batch| batch.num_rows())
            .sum::<usize>();
        assert_eq!(rows, 1);
    }

    #[rstest]
    fn test_subscription_records_greeks_once_and_unsubscribes() {
        use nautilus_common::msgbus::{MStr, publish_any, publish_greeks};
        use nautilus_serialization::arrow::{DecodeDataFromRecordBatch, custom::CustomDataDecoder};
        let temp_dir = TempDir::new().unwrap();

        let writer = Rc::new(RefCell::new(FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            Some(0),
        )));
        let greeks = GreeksData::from_delta("AUD/USD.SIM".parse().unwrap(), 1.25, 8.0, 11.into());
        let portfolio = greeks.to_portfolio_greeks();
        let greeks_topic = MStr::topic("data.GreeksData.instrument_id=AUD/USD.SIM").unwrap();
        let portfolio_topic = MStr::topic("data.PortfolioGreeks").unwrap();
        let handler = FeatherWriter::subscribe_to_message_bus(writer.clone()).unwrap();
        publish_greeks(greeks_topic, &greeks);
        publish_any(portfolio_topic, &portfolio);
        FeatherWriter::unsubscribe_from_message_bus(&handler);
        publish_greeks(greeks_topic, &greeks);
        publish_any(portfolio_topic, &portfolio);
        writer.borrow_mut().close().unwrap();
        let mut counts = HashMap::new();

        for batch in feather_files(&temp_dir.path().join("data/custom"), FEATHER_EXTENSION)
            .iter()
            .flat_map(|path| read_feather_batches(path))
        {
            let schema = batch.schema();
            let name = schema.metadata()["type_name"].clone();
            *counts.entry(name.clone()).or_insert(0) += batch.num_rows();
            let decoded =
                CustomDataDecoder::decode_data_batch(&schema.metadata().into(), batch).unwrap();
            assert_eq!(decoded.len(), 1);

            let Data::Custom(custom) = &decoded[0] else {
                panic!("expected custom data")
            };

            match name.as_str() {
                "GreeksData" => {
                    assert_eq!(
                        custom.data_type,
                        CustomDataType::new(
                            "GreeksData",
                            None,
                            Some(greeks.instrument_id.to_string())
                        )
                    );
                    assert_eq!(
                        custom.data.as_any().downcast_ref::<GreeksData>(),
                        Some(&greeks)
                    );
                }
                "PortfolioGreeks" => {
                    assert_eq!(
                        custom.data_type,
                        CustomDataType::new("PortfolioGreeks", None, None)
                    );
                    assert_eq!(
                        custom.data.as_any().downcast_ref::<PortfolioGreeks>(),
                        Some(&portfolio)
                    );
                }
                _ => panic!("unexpected custom data type {name}"),
            }
        }

        assert_eq!(
            counts,
            HashMap::from([
                ("GreeksData".to_string(), 1),
                ("PortfolioGreeks".to_string(), 1),
            ])
        );
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_message_write_error_reaches_flush_or_close(#[case] close: bool) {
        let temp_dir = TempDir::new().unwrap();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            Some(0),
        );

        let quote = QuoteTick::new(
            InstrumentId::from("AUD/USD.SIM"),
            ERROR_PRICE,
            ERROR_PRICE,
            Quantity::from("1"),
            Quantity::from("2"),
            3.into(),
            4.into(),
        );
        let write_error = writer.write_any_message(&quote).unwrap_err().to_string();

        let error = if close {
            StreamingSink::close(&mut writer)
        } else {
            StreamingSink::flush(&mut writer)
        }
        .unwrap_err();

        assert_eq!(error.to_string(), write_error);
    }

    #[rstest]
    fn test_writer_manager_keys() {
        let temp_dir = TempDir::new().unwrap();

        // Create a test time source
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));
        let timestamp = clock.timestamp_ns();

        let mut manager = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            clock,
            RotationConfig::NoRotation,
            None,
            None, // flush_interval_ms
        );

        let instrument_id = "AAPL.AAPL";

        // Write a dummy value
        let quote = QuoteTick::new(
            InstrumentId::from(instrument_id),
            Price::from("100.0"),
            Price::from("100.0"),
            Quantity::from("100.0"),
            Quantity::from("100.0"),
            UnixNanos::from(1_000_000_000_000_000_000),
            UnixNanos::from(1_000_000_000_000_000_000),
        );

        let trade = TradeTick::new(
            InstrumentId::from(instrument_id),
            Price::from("100.0"),
            Quantity::from("100.0"),
            AggressorSide::Buy,
            TradeId::from("1"),
            UnixNanos::from(1_000_000_000_000_000_000),
            UnixNanos::from(1_000_000_000_000_000_000),
        );

        manager.write(quote).unwrap();
        manager.write(trade).unwrap();

        // Check keys and paths for quotes and trades
        let path = manager.get_writer_path(QuoteTick::catalog_family());
        let expected_path = temp_dir
            .path()
            .join("quotes")
            .join(format!("quotes_{timestamp}.feather"));
        assert_eq!(path.path, expected_path);
        assert!(manager.writers.contains_key(&path));
        let writer = manager.writers.get(&path).unwrap();
        assert!(writer.size() > 0);

        let path = manager.get_writer_path(TradeTick::catalog_family());
        let expected_path = temp_dir
            .path()
            .join("trades")
            .join(format!("trades_{timestamp}.feather"));
        assert_eq!(path.path, expected_path);
        assert!(manager.writers.contains_key(&path));
        let writer = manager.writers.get(&path).unwrap();
        assert!(writer.size() > 0);
    }

    #[rstest]
    #[case::quotes(NautilusDataType::QuoteTick.into(), "quotes/quotes_0.feather")]
    #[case::record(NautilusRecordType::OrderFilled.into(), "order_filled/order_filled_0.feather")]
    #[case::instrument_class(
        CatalogDataType::Instrument(NautilusInstrumentType::CurrencyPair),
        "instruments/currency_pair/instruments_0.feather"
    )]
    #[case::custom(
        NautilusDataType::Custom { type_name: "Signal".to_string() }.into(),
        "data/custom/Signal/Signal_0.feather"
    )]
    fn writer_paths_hold_one_file_per_type(
        #[case] data_type: CatalogDataType,
        #[case] expected: &str,
    ) {
        let temp_dir = TempDir::new().unwrap();

        let manager = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            None,
        );

        let path = manager.build_writer_path(&data_type, UnixNanos::default(), 0);

        assert_eq!(path, temp_dir.path().join(expected));
    }

    #[rstest]
    fn existing_feather_writer_implements_streaming_data_sink() {
        let temp_dir = TempDir::new().unwrap();
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            clock,
            RotationConfig::NoRotation,
            None,
            None,
        );

        let quote = QuoteTick::new(
            InstrumentId::from("AUD/USD.SIM"),
            Price::from("1.0"),
            Price::from("1.1"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
        );

        StreamingSink::write_data(&mut writer, Data::Quote(quote)).unwrap();
        StreamingSink::flush(&mut writer).unwrap();
        StreamingSink::close(&mut writer).unwrap();

        let files = feather_files(&temp_dir.path().join("quotes"), FEATHER_EXTENSION);
        assert_eq!(files.len(), 1);
        let identifiers =
            identifiers_from_record_batches(&read_feather_batches(&files[0])).unwrap();
        assert_eq!(identifiers, vec!["AUD/USD.SIM".to_string()]);
    }

    // The `ts_init` of every quote in a sealed file, in file order
    fn timestamps(path: &Path) -> Vec<u64> {
        read_quotes(path)
            .into_iter()
            .map(|data| match data {
                Data::Quote(quote) => quote.ts_init.as_u64(),
                other => panic!("not a quote: {other:?}"),
            })
            .collect()
    }

    // Every sealed file's timestamps, ordered by content
    fn sealed_timestamps(directory: &Path) -> Vec<Vec<u64>> {
        let mut files: Vec<_> = feather_files(directory, FEATHER_EXTENSION)
            .iter()
            .map(|path| timestamps(path))
            .collect();
        files.sort();
        files
    }

    #[rstest]
    fn scheduled_rotation_keeps_time_of_day_anchor_after_late_rotation() {
        let temp_dir = TempDir::new().unwrap();
        let quotes = NautilusDataType::QuoteTick.into();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::ScheduledDates {
                interval_ns: 86_400_000_000_000,
                rotation_time: UnixNanos::from(36_000_000_000_000_u64),
                rotation_timezone: jiff::tz::TimeZone::UTC,
            },
            None,
            None,
        );

        // 2026-01-01 09:00:00 UTC: the file rotates at 10:00
        writer.write(quote_at(1_767_258_000_000_000_000)).unwrap();
        assert_eq!(
            writer.get_next_rotation_time(&quotes),
            Some(UnixNanos::from(1_767_261_600_000_000_000_u64)),
        );

        // The first row after it, at 10:30, opens the next file, which rotates at 10:00 tomorrow
        writer.write(quote_at(1_767_263_400_000_000_000)).unwrap();
        assert_eq!(
            writer.get_next_rotation_time(&quotes),
            Some(UnixNanos::from(1_767_348_000_000_000_000_u64)),
        );
        assert_eq!(
            sealed_timestamps(temp_dir.path()),
            vec![vec![1_767_258_000_000_000_000]]
        );
    }

    // The prints of one fill share a `ts_init`; a scheduled rotation between them left the catalog
    // two files with touching ranges, which its promotion refuses
    #[rstest]
    fn scheduled_rotation_opens_the_next_file_before_the_first_row_past_the_boundary() {
        let temp_dir = TempDir::new().unwrap();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::ScheduledDates {
                interval_ns: 3_600_000_000_000,
                rotation_time: UnixNanos::default(),
                rotation_timezone: jiff::tz::TimeZone::UTC,
            },
            None,
            None,
        );

        // 2026-11-07 17:47:15 UTC, then two rows at 18:14:41.380125727 UTC
        let (before, after) = (1_794_073_635_000_000_000_u64, 1_794_075_281_380_125_727_u64);
        writer.write(quote_at(before)).unwrap();
        writer.write(quote_at(after)).unwrap();
        writer.write(quote_at(after)).unwrap();
        assert_eq!(sealed_timestamps(temp_dir.path()), vec![vec![before]]);

        writer.close().unwrap();
        assert_eq!(
            sealed_timestamps(temp_dir.path()),
            vec![vec![before], vec![after, after]]
        );
    }

    // `write_batch` stages its identifier groups in hash order. Rotating group by group could
    // seal the file on the later row of one group and then put the other group's row, sharing the
    // sealed file's last `ts_init`, in the next file: the rows of one call share one file
    #[rstest]
    fn a_batch_shares_one_rotation_decision_whatever_its_group_order() {
        let temp_dir = TempDir::new().unwrap();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::Interval { interval_ns: 10 },
            None,
            None,
        );

        writer.write(quote_at(1)).unwrap();
        writer
            .write_data_batch(vec![
                Data::from(quote_at(1)),
                Data::from(quote_for("EUR/USD.SIM", 11)),
            ])
            .unwrap();
        assert_eq!(sealed_timestamps(temp_dir.path()), Vec::<Vec<u64>>::new());

        // The rotation the batch's row at 11 made due opens the next file at the next later row
        writer.write(quote_at(12)).unwrap();
        writer.close().unwrap();

        // The groups' order within the file follows their map
        let mut files = sealed_timestamps(temp_dir.path());
        for file in &mut files {
            file.sort_unstable();
        }
        assert_eq!(files, vec![vec![1, 1, 11], vec![12]]);
    }

    #[rstest]
    fn size_rotation_waits_for_the_next_ts_init() {
        let temp_dir = TempDir::new().unwrap();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::Size { max_size: 1 },
            None,
            None,
        );

        for ts in [1, 1, 2, 2, 3] {
            writer.write(quote_at(ts)).unwrap();
        }
        writer.close().unwrap();

        assert_eq!(
            sealed_timestamps(temp_dir.path()),
            vec![vec![1, 1], vec![2, 2], vec![3]]
        );
    }

    fn unrotated_writer(directory: &Path) -> FeatherWriter {
        FeatherWriter::new(
            directory.to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            Some(0),
        )
        .with_hold_newest(true)
    }

    #[rstest]
    fn promotion_seal_moves_the_newest_ts_init_to_the_next_file(
        #[values(false, true)] batched: bool,
        #[values(0, 2, 3)] flushed: usize,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let mut writer = unrotated_writer(temp_dir.path());
        let staged = [1, 2, 2].map(quote_at);

        let write = |writer: &mut FeatherWriter, quotes: &[QuoteTick]| {
            if batched {
                writer.write_batch(quotes.to_vec()).unwrap();
            } else {
                for quote in quotes {
                    writer.write(*quote).unwrap();
                }
            }
        };

        // The rows staged before the flush are written, the rest stay buffered
        write(&mut writer, &staged[..flushed]);
        writer.flush().unwrap();
        write(&mut writer, &staged[flushed..]);
        writer.seal_for_promotion().unwrap();
        let sealed_at_promotion = sealed_timestamps(temp_dir.path());
        let held_at_promotion = feather_files(temp_dir.path(), FEATHER_HELD_EXTENSION);
        let open_at_promotion = feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION).len();
        writer.write(quote_at(2)).unwrap();
        writer.write(quote_at(3)).unwrap();
        writer.close().unwrap();

        assert_eq!(sealed_at_promotion, vec![vec![1]]);
        assert_eq!(held_at_promotion, Vec::<PathBuf>::new());
        assert_eq!(open_at_promotion, 1);
        assert_eq!(
            sealed_timestamps(temp_dir.path()),
            vec![vec![1], vec![2, 2, 2, 3]]
        );
    }

    #[rstest]
    #[case::every_identifier_reaches_the_newest(&[("AAA.SIM", 1), ("BBB.SIM", 1), ("AAA.SIM", 2), ("BBB.SIM", 2)])]
    #[case::one_identifier_reaches_the_newest(&[("AAA.SIM", 1), ("BBB.SIM", 1), ("AAA.SIM", 2)])]
    fn promotion_seal_holds_the_newest_ts_init_of_a_batch_of_identifiers(
        #[case] staged: &[(&str, u64)],
    ) {
        let temp_dir = TempDir::new().unwrap();
        let mut writer = unrotated_writer(temp_dir.path());
        let quotes = staged
            .iter()
            .map(|&(instrument_id, ts)| quote_for(instrument_id, ts))
            .collect();

        writer.write_batch(quotes).unwrap();
        writer.seal_for_promotion().unwrap();
        let sealed_at_promotion = sealed_timestamps(temp_dir.path());
        writer.close().unwrap();

        assert_eq!(sealed_at_promotion, vec![vec![1, 1]]);
    }

    // Rows written at one `ts_init` count toward the size that rotates the file before the next
    #[rstest]
    #[case::written(false)]
    #[case::held_at_promotion(true)]
    fn size_rotation_counts_the_newest_ts_init(#[case] promoted: bool) {
        let temp_dir = TempDir::new().unwrap();
        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::Size { max_size: 50_000 },
            None,
            Some(0),
        )
        .with_hold_newest(true);

        writer.write(quote_at(1)).unwrap();
        writer.write_batch(vec![quote_at(2); 2_000]).unwrap();

        if promoted {
            writer.seal_for_promotion().unwrap();
        }

        writer.write(quote_at(3)).unwrap();
        writer.close().unwrap();
        let rows = sealed_timestamps(temp_dir.path())
            .iter()
            .map(|file| (file[0], file.len()))
            .collect::<Vec<_>>();

        let expected = if promoted {
            vec![(1, 1), (2, 2_000), (3, 1)]
        } else {
            vec![(1, 2_001), (3, 1)]
        };
        assert_eq!(rows, expected);
    }

    // A writer that does not hold the newest rows back keeps a batch in write order
    #[rstest]
    fn unheld_rows_keep_their_write_order() {
        let temp_dir = TempDir::new().unwrap();
        let mut writer = unrotated_writer(temp_dir.path()).with_hold_newest(false);

        writer
            .write_batch(vec![quote_at(23), quote_at(11)])
            .unwrap();
        writer.close().unwrap();

        assert_eq!(sealed_timestamps(temp_dir.path()), vec![vec![23, 11]]);
    }

    // A writer holding the newest rows back moves them to the next file at the row cap
    #[rstest]
    #[case::held_at_the_cap(
        true,
        DEFAULT_DATA_BATCH_CHUNK_SIZE,
        vec![vec![1]],
        vec![(1, 1), (2, DEFAULT_DATA_BATCH_CHUNK_SIZE)]
    )]
    #[case::held_below_the_cap(
        true,
        DEFAULT_DATA_BATCH_CHUNK_SIZE - 1,
        vec![],
        vec![(1, DEFAULT_DATA_BATCH_CHUNK_SIZE)]
    )]
    #[case::not_held(
        false,
        DEFAULT_DATA_BATCH_CHUNK_SIZE,
        vec![],
        vec![(1, DEFAULT_DATA_BATCH_CHUNK_SIZE + 1)]
    )]
    fn newest_ts_init_at_the_row_cap_opens_the_next_file(
        #[case] hold_newest: bool,
        #[case] newest_rows: usize,
        #[case] expected_sealed_at_the_cap: Vec<Vec<u64>>,
        #[case] expected_files: Vec<(u64, usize)>,
        #[values(false, true)] flushed: bool,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let mut writer = unrotated_writer(temp_dir.path()).with_hold_newest(hold_newest);

        writer.write(quote_at(1)).unwrap();
        writer.write(quote_at(2)).unwrap();

        if flushed {
            writer.flush().unwrap();
        }

        writer
            .write_batch(vec![quote_at(2); newest_rows - 1])
            .unwrap();
        let sealed_at_the_cap = sealed_timestamps(temp_dir.path());
        writer.close().unwrap();
        let files = sealed_timestamps(temp_dir.path())
            .iter()
            .map(|file| (file[0], file.len()))
            .collect::<Vec<_>>();

        assert_eq!(sealed_at_the_cap, expected_sealed_at_the_cap);
        assert_eq!(files, expected_files);
    }

    #[rstest]
    fn failed_copy_keeps_the_retained_group_at_the_row_cap() {
        let directory = TempDir::new().unwrap();
        let mut writer = unrotated_writer(directory.path());
        writer.write(quote_at(1)).unwrap();

        let owner = writer.get_writer_path(NautilusDataType::QuoteTick.into());
        let held = owner.path.with_extension(FEATHER_HELD_EXTENSION);
        File::create(&held).unwrap();

        let cap = DEFAULT_DATA_BATCH_CHUNK_SIZE;
        let first = writer.write_batch(vec![quote_at(2); cap]).unwrap_err();
        let first_retained = writer.writers[&owner].newest_rows();
        let second = writer.write(quote_at(2)).unwrap_err();
        let second_retained = writer.writers[&owner].newest_rows();

        fs::remove_file(&held).unwrap();
        writer.write(quote_at(2)).unwrap();
        writer.close().unwrap();

        assert_eq!(
            [
                first.downcast_ref::<io::Error>().unwrap().kind(),
                second.downcast_ref::<io::Error>().unwrap().kind(),
            ],
            [io::ErrorKind::AlreadyExists; 2]
        );
        assert_eq!([first_retained, second_retained], [cap; 2]);
        assert_eq!(
            sealed_timestamps(directory.path()),
            vec![vec![1], vec![2; cap + 1]]
        );
    }

    #[rstest]
    #[case::open(false)]
    #[case::sealed(true)]
    fn held_copy_retries_at_a_free_destination(#[case] sealed: bool) {
        let directory = TempDir::new().unwrap();
        let mut writer = unrotated_writer(directory.path());
        writer.write(quote_at(1)).unwrap();
        writer.write(quote_at(2)).unwrap();

        let owner = writer.get_writer_path(NautilusDataType::QuoteTick.into());
        let next = writer.reserve_writer_path(owner.data_type.clone());

        let mut other = unrotated_writer(directory.path());
        other.write(quote_at(3)).unwrap();
        other.flush().unwrap();
        if sealed {
            other.close().unwrap();
        }

        let copy = writer.writers[&owner]
            .copy_newest(&next.path, &writer.rotation_config)
            .unwrap();
        writer.finish_hold(&owner, next, copy, 2).unwrap();
        writer.write(quote_at(2)).unwrap();
        writer.close().unwrap();
        other.close().unwrap();

        assert_eq!(
            sealed_timestamps(directory.path()),
            vec![vec![1], vec![2, 2], vec![3]]
        );
    }

    #[rstest]
    fn writer_rejects_a_destination_sealed_after_path_selection() {
        let directory = TempDir::new().unwrap();
        let mut writer = unrotated_writer(directory.path());
        let stale = writer.reserve_writer_path(NautilusDataType::QuoteTick.into());
        let partial = stale.path.with_extension(FEATHER_PARTIAL_EXTENSION);

        let mut other = unrotated_writer(directory.path());
        other.write(quote_at(1)).unwrap();
        other.close().unwrap();

        let error = writer.create_writer(stale, &quote_at(2)).unwrap_err();
        writer.write(quote_at(2)).unwrap();
        writer.close().unwrap();

        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(!partial.exists());
        assert_eq!(sealed_timestamps(directory.path()), vec![vec![1], vec![2]]);
    }

    #[rstest]
    fn failed_held_move_recovers_and_notifies_both_files() {
        let directory = TempDir::new().unwrap();
        let (sealed_tx, sealed_rx) = std::sync::mpsc::channel();
        let mut writer = unrotated_writer(directory.path()).with_sealed_sender(sealed_tx);
        writer.write(quote_at(1)).unwrap();
        writer.write(quote_at(2)).unwrap();

        let owner = writer.get_writer_path(NautilusDataType::QuoteTick.into());

        let next = FileWriterPath {
            path: directory.path().join("missing").join("quotes_0.feather"),
            data_type: owner.data_type.clone(),
        };

        let copy = writer.writers[&owner]
            .copy_newest(&next.path, &writer.rotation_config)
            .unwrap();

        let error = writer.finish_hold(&owner, next, copy, 2).unwrap_err();
        let mut notified = sealed_rx.try_iter().collect::<Vec<_>>();
        notified.sort();

        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(sealed_timestamps(directory.path()), vec![vec![1], vec![2]]);
        assert_eq!(notified, feather_files(directory.path(), FEATHER_EXTENSION));
    }

    // The held rows are the next file's first, so they set its interval boundary
    #[rstest]
    fn promotion_seal_starts_the_next_rotation_interval_at_the_held_rows() {
        let temp_dir = TempDir::new().unwrap();
        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::Interval { interval_ns: 10 },
            None,
            Some(0),
        )
        .with_hold_newest(true);

        writer.write(quote_at(1)).unwrap();
        writer.write(quote_at(2)).unwrap();
        writer.seal_for_promotion().unwrap();

        for ts in [11, 12] {
            writer.write(quote_at(ts)).unwrap();
        }

        writer.close().unwrap();

        assert_eq!(
            sealed_timestamps(temp_dir.path()),
            vec![vec![1], vec![2, 11], vec![12]]
        );
    }

    #[rstest]
    fn promotion_seal_keeps_a_file_holding_only_the_newest_ts_init_open() {
        let temp_dir = TempDir::new().unwrap();
        let mut writer = unrotated_writer(temp_dir.path());

        writer.write(quote_at(1)).unwrap();
        writer.flush().unwrap();
        writer.seal_for_promotion().unwrap();
        writer.seal_for_promotion().unwrap();
        let sealed_at_promotions = sealed_timestamps(temp_dir.path());
        writer.close().unwrap();

        assert_eq!(sealed_at_promotions, Vec::<Vec<u64>>::new());
        assert_eq!(sealed_timestamps(temp_dir.path()), vec![vec![1]]);
    }

    // A late row follows the newest rows in the file, so they can no longer be cut off its end
    #[rstest]
    fn promotion_seal_seals_the_whole_file_after_a_late_row(#[values(false, true)] flushed: bool) {
        let temp_dir = TempDir::new().unwrap();
        let mut writer = unrotated_writer(temp_dir.path());

        writer.write(quote_at(1)).unwrap();
        writer.write(quote_at(3)).unwrap();

        if flushed {
            writer.flush().unwrap();
        }

        writer.write(quote_at(2)).unwrap();
        writer.seal_for_promotion().unwrap();
        let sealed_at_promotion = sealed_timestamps(temp_dir.path());
        writer.close().unwrap();

        assert_eq!(sealed_at_promotion, vec![vec![1, 3, 2]]);
    }

    #[rstest]
    fn seal_includes_the_newest_ts_init_a_promotion_seal_kept_open() {
        let temp_dir = TempDir::new().unwrap();
        let mut writer = unrotated_writer(temp_dir.path());

        writer.write(quote_at(1)).unwrap();
        writer.write(quote_at(2)).unwrap();
        writer.seal_for_promotion().unwrap();
        writer.seal().unwrap();

        assert_eq!(sealed_timestamps(temp_dir.path()), vec![vec![1], vec![2]]);
        assert!(feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION).is_empty());
    }

    #[rstest]
    #[case::modify(true)]
    #[case::cancel(false)]
    fn test_command_denied_dynamic_round_trip(
        #[case] modify: bool,
        #[values(false, true)] envelope: bool,
    ) {
        use nautilus_core::UUID4;
        use nautilus_model::{
            events::order::spec::{OrderCancelDeniedSpec, OrderModifyDeniedSpec},
            identifiers::{AccountId, ClientOrderId, StrategyId, TraderId, VenueOrderId},
        };
        use nautilus_serialization::arrow::DecodeTypedFromRecordBatch;
        let cause = UUID4::new();
        let trader = TraderId::from("WRITER-017");
        let strategy = StrategyId::from("S-DENIAL-019");
        let instrument = InstrumentId::from("ETHUSDT-PERP.BINANCE");
        let client = ClientOrderId::from("O-DENIAL-023");
        let venue = VenueOrderId::from("V-DENIAL-029");
        let account = AccountId::from("BINANCE-031");

        let event = if modify {
            OrderEventAny::ModifyDenied(
                OrderModifyDeniedSpec::builder()
                    .trader_id(trader)
                    .strategy_id(strategy)
                    .instrument_id(instrument)
                    .client_order_id(client)
                    .venue_order_id(venue)
                    .account_id(account)
                    .reason("not sent to modify".into())
                    .ts_event(37.into())
                    .ts_init(41.into())
                    .causation_id(cause)
                    .build(),
            )
        } else {
            OrderEventAny::CancelDenied(
                OrderCancelDeniedSpec::builder()
                    .trader_id(trader)
                    .strategy_id(strategy)
                    .instrument_id(instrument)
                    .client_order_id(client)
                    .venue_order_id(venue)
                    .account_id(account)
                    .reason("not sent to cancel".into())
                    .ts_event(43.into())
                    .ts_init(47.into())
                    .causation_id(cause)
                    .build(),
            )
        };

        let temp = TempDir::new().unwrap();
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));

        let mut writer = FeatherWriter::new(
            temp.path().to_path_buf(),
            clock,
            RotationConfig::NoRotation,
            None,
            None,
        );

        let written = if envelope {
            writer.write_any_message(&event).unwrap()
        } else {
            match &event {
                OrderEventAny::ModifyDenied(event) => writer.write_any_message(event).unwrap(),
                OrderEventAny::CancelDenied(event) => writer.write_any_message(event).unwrap(),
                _ => unreachable!(),
            }
        };

        assert!(written);
        writer.close().unwrap();
        let files = feather_files(temp.path(), "feather");
        assert_eq!(files.len(), 1);
        let mut recovered = Vec::new();

        for batch in read_feather_batches(&files[0]) {
            let metadata = HashMap::from(batch.schema_ref().metadata());
            assert_eq!(
                metadata.get("type_name").unwrap(),
                if modify {
                    "OrderModifyDenied"
                } else {
                    "OrderCancelDenied"
                }
            );

            if modify {
                recovered.extend(
                    OrderModifyDenied::decode_typed_batch(&metadata, batch)
                        .unwrap()
                        .into_iter()
                        .map(OrderEventAny::ModifyDenied),
                );
            } else {
                recovered.extend(
                    OrderCancelDenied::decode_typed_batch(&metadata, batch)
                        .unwrap()
                        .into_iter()
                        .map(OrderEventAny::CancelDenied),
                );
            }
        }

        assert_eq!(recovered, vec![event]);
    }

    #[rstest]
    fn test_file_writer_round_trip() {
        let instrument_id = "AAPL.AAPL";

        // Write a dummy value.
        let quote = QuoteTick::new(
            InstrumentId::from(instrument_id),
            Price::from("100.0"),
            Price::from("100.0"),
            Quantity::from("100.0"),
            Quantity::from("100.0"),
            UnixNanos::from(100),
            UnixNanos::from(100),
        );
        let metadata = QuoteTick::metadata(&quote);
        let schema = QuoteTick::get_schema(Some(metadata.clone()));
        let batch = QuoteTick::encode_batch(&QuoteTick::metadata(&quote), &[quote]).unwrap();

        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("quotes.feather");
        let mut file =
            FeatherFile::create(&path, &schema, &RotationConfig::NoRotation, false).unwrap();
        file.write_record_batches(std::slice::from_ref(&batch))
            .unwrap();
        file.seal().unwrap();

        assert!(!path.with_extension(FEATHER_PARTIAL_EXTENSION).exists());
        let mut reader = StreamReader::try_new(File::open(&path).unwrap(), None).unwrap();

        let read_metadata = reader.schema().metadata().clone();
        let mut expected_metadata = metadata.clone();
        expected_metadata.insert("type_name".to_string(), "QuoteTick".to_string());
        assert_eq!(read_metadata, expected_metadata);

        let read_batch = reader.next().unwrap().unwrap();
        assert_eq!(read_batch.column(0), batch.column(0));

        let decoded = QuoteTick::decode_data_batch(&metadata, batch).unwrap();
        assert_eq!(decoded[0], Data::from(quote));
    }

    #[rstest]
    fn test_round_trip() {
        // Create a temporary directory for base path
        let temp_dir = TempDir::new_in(".").unwrap();

        // Create a test time source
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));

        let mut manager = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            clock,
            RotationConfig::NoRotation,
            None,
            None, // flush_interval_ms
        );

        let instrument_id = "AAPL.AAPL";

        // Write a dummy value.
        let quote = QuoteTick::new(
            InstrumentId::from(instrument_id),
            Price::from("100.0"),
            Price::from("100.0"),
            Quantity::from("100.0"),
            Quantity::from("100.0"),
            UnixNanos::from(100),
            UnixNanos::from(100),
        );

        let trade = TradeTick::new(
            InstrumentId::from(instrument_id),
            Price::from("100.0"),
            Quantity::from("100.0"),
            AggressorSide::Buy,
            TradeId::from("1"),
            UnixNanos::from(100),
            UnixNanos::from(100),
        );

        manager.write(quote).unwrap();
        manager.write(trade).unwrap();

        let paths = manager.writers.keys().cloned().collect::<Vec<_>>();
        assert_eq!(paths.len(), 2);

        manager.close().unwrap();

        let mut recovered_quotes = Vec::new();
        let mut recovered_trades = Vec::new();

        for path in paths {
            let path_str = path.path;
            for batch in read_feather_batches(&path_str) {
                let metadata = batch.schema_ref().metadata().into();
                if path_str.to_str().unwrap().contains("quotes") {
                    let decoded = QuoteTick::decode_data_batch(&metadata, batch).unwrap();
                    recovered_quotes.extend(decoded);
                } else if path_str.to_str().unwrap().contains("trades") {
                    let decoded = TradeTick::decode_data_batch(&metadata, batch).unwrap();
                    recovered_trades.extend(decoded);
                }
            }
        }

        // Assert that the recovered data matches the written data
        assert_eq!(recovered_quotes.len(), 1, "Expected one QuoteTick record");
        assert_eq!(recovered_trades.len(), 1, "Expected one TradeTick record");

        // Check key fields to ensure the data round-tripped correctly
        assert_eq!(recovered_quotes[0], Data::from(quote));
        assert_eq!(recovered_trades[0], Data::from(trade));
    }

    #[rstest]
    fn test_write_data_enum() {
        let temp_dir = TempDir::new().unwrap();
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            clock,
            RotationConfig::NoRotation,
            None,
            None,
        );

        let quote = QuoteTick::new(
            InstrumentId::from("AUD/USD.SIM"),
            Price::from("1.0"),
            Price::from("1.0"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(1000),
            UnixNanos::from(1000),
        );

        // Test writing via write_data
        writer.write_data(Data::Quote(quote)).unwrap();
        writer.flush().unwrap();

        // Verify file was created
        assert!(!writer.writers.is_empty() || temp_dir.path().read_dir().unwrap().count() > 0);
    }

    #[rstest]
    fn test_write_data_all_types() {
        let temp_dir = TempDir::new().unwrap();
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            clock,
            RotationConfig::NoRotation,
            None,
            None,
        );

        let instrument_id = InstrumentId::from("AUD/USD.SIM");

        // Test all data types
        let quote = QuoteTick::new(
            instrument_id,
            Price::from("1.0"),
            Price::from("1.0"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(1000),
            UnixNanos::from(1000),
        );
        writer.write_data(Data::Quote(quote)).unwrap();

        let trade = TradeTick::new(
            instrument_id,
            Price::from("1.0"),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::from("1"),
            UnixNanos::from(2000),
            UnixNanos::from(2000),
        );
        writer.write_data(Data::Trade(trade)).unwrap();

        let delta = OrderBookDelta::clear(
            instrument_id,
            0,
            UnixNanos::from(3000),
            UnixNanos::from(3000),
        );
        writer.write_data(Data::BookDelta(delta)).unwrap();

        writer.flush().unwrap();
    }

    #[rstest]
    fn test_auto_flush() {
        let temp_dir = TempDir::new().unwrap();
        let shared_time = Arc::new(AtomicU64::new(0));
        let clock = WriterClock::Test(Arc::clone(&shared_time));

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            clock,
            RotationConfig::NoRotation,
            None,
            Some(100), // 100ms flush interval
        );

        let quote = QuoteTick::new(
            InstrumentId::from("AUD/USD.SIM"),
            Price::from("1.0"),
            Price::from("1.0"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(1000),
            UnixNanos::from(1000),
        );

        // Write first quote; interval not elapsed, so nothing is flushed yet
        writer.write(quote).unwrap();
        assert_eq!(writer.writers.len(), 1);
        assert_eq!(writer.last_flush_ns, UnixNanos::from(0));

        // Advance the shared time source past the 100ms flush interval
        shared_time.store(200_000_000, Ordering::Relaxed);

        // Second write hits the flush boundary: both quotes reach the same open file
        let quote2 = QuoteTick::new(
            InstrumentId::from("AUD/USD.SIM"),
            Price::from("1.1"),
            Price::from("1.1"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(2000),
            UnixNanos::from(2000),
        );
        writer.write(quote2).unwrap();

        // Windows locks block reads through other handles, so the open file is measured instead:
        // if closing adds only the 8-byte end-of-stream marker, both quotes were already on disk
        let partial = feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION);
        let flushed_len = fs::metadata(&partial[0]).unwrap().len();
        let open_writers = writer.writers.len();
        let last_flush_ns = writer.last_flush_ns;
        let sealed_before_close = feather_files(temp_dir.path(), FEATHER_EXTENSION);
        writer.close().unwrap();

        let sealed = partial[0].with_extension("");
        let sealed_rows = read_feather_batches(&sealed)
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>();
        assert_eq!(open_writers, 1);
        assert_eq!(last_flush_ns, UnixNanos::from(200_000_000));
        assert_eq!(partial.len(), 1);
        assert!(sealed_before_close.is_empty());
        assert_eq!(fs::metadata(&sealed).unwrap().len(), flushed_len + 8);
        assert_eq!(sealed_rows, 2);
    }

    #[rstest]
    fn flushes_append_to_one_file_per_type_until_close() {
        let temp_dir = TempDir::new().unwrap();
        let shared_time = Arc::new(AtomicU64::new(0));

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::clone(&shared_time)),
            RotationConfig::NoRotation,
            None,
            Some(1_000),
        );

        let quotes = (1..=10)
            .map(|minute| {
                QuoteTick::new(
                    InstrumentId::from("AUD/USD.SIM"),
                    Price::from("1.0"),
                    Price::from("1.1"),
                    Quantity::from("1000"),
                    Quantity::from("1000"),
                    UnixNanos::from(minute * 60_000_000_000),
                    UnixNanos::from(minute * 60_000_000_000),
                )
            })
            .collect::<Vec<_>>();

        // Each write crosses a flush interval, as a 1-minute bar does in a backtest
        for quote in &quotes {
            shared_time.store(quote.ts_init.as_u64(), Ordering::Relaxed);
            writer.write(*quote).unwrap();
        }

        let partial_before_close = feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION);
        let sealed_before_close = feather_files(temp_dir.path(), FEATHER_EXTENSION);
        writer.close().unwrap();
        let sealed = feather_files(temp_dir.path(), FEATHER_EXTENSION);

        let recovered = read_feather_batches(&sealed[0])
            .into_iter()
            .flat_map(|batch| {
                let metadata = batch.schema().metadata().into();
                QuoteTick::decode_data_batch(&metadata, batch).unwrap()
            })
            .collect::<Vec<_>>();

        assert_eq!(partial_before_close.len(), 1);
        assert!(sealed_before_close.is_empty());
        assert_eq!(sealed.len(), 1);
        assert!(feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION).is_empty());
        assert_eq!(
            recovered,
            quotes.into_iter().map(Data::from).collect::<Vec<_>>()
        );
    }

    #[rstest]
    #[case::below_row_cap(3, 1, vec![3])]
    #[case::above_row_cap(
        DEFAULT_DATA_BATCH_CHUNK_SIZE + 1,
        1,
        vec![DEFAULT_DATA_BATCH_CHUNK_SIZE, 1]
    )]
    #[case::above_row_cap_at_one_ts_init(
        DEFAULT_DATA_BATCH_CHUNK_SIZE + 1,
        0,
        vec![DEFAULT_DATA_BATCH_CHUNK_SIZE, 1]
    )]
    fn writes_between_flushes_append_one_batch_per_row_cap(
        #[case] count: usize,
        #[case] ts_init_step: u64,
        #[case] expected_batch_rows: Vec<usize>,
        #[values(false, true)] hold_newest: bool,
    ) {
        let temp_dir = TempDir::new().unwrap();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            Some(0),
        )
        .with_hold_newest(hold_newest);
        let instrument_ids = [
            InstrumentId::from("AUD/USD.SIM"),
            InstrumentId::from("EUR/USD.SIM"),
        ];

        for index in 0..count {
            writer
                .write(QuoteTick::new(
                    instrument_ids[index % 2],
                    Price::from("1.0"),
                    Price::from("1.1"),
                    Quantity::from("1000"),
                    Quantity::from("1000"),
                    UnixNanos::from(index as u64 * ts_init_step),
                    UnixNanos::from(index as u64 * ts_init_step),
                ))
                .unwrap();
        }

        writer.close().unwrap();
        let sealed = feather_files(temp_dir.path(), FEATHER_EXTENSION);
        let batch_rows = StreamReader::try_new(File::open(&sealed[0]).unwrap(), None)
            .unwrap()
            .map(|batch| batch.unwrap().num_rows())
            .collect::<Vec<_>>();

        assert_eq!(sealed.len(), 1);
        assert_eq!(batch_rows, expected_batch_rows);
    }

    #[rstest]
    fn drop_seals_open_files() {
        let temp_dir = TempDir::new().unwrap();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            None,
        );
        writer
            .write(QuoteTick::new(
                InstrumentId::from("AUD/USD.SIM"),
                Price::from("1.0"),
                Price::from("1.1"),
                Quantity::from("1000"),
                Quantity::from("1000"),
                UnixNanos::from(1_000),
                UnixNanos::from(1_000),
            ))
            .unwrap();

        drop(writer);

        assert_eq!(feather_files(temp_dir.path(), FEATHER_EXTENSION).len(), 1);
        assert!(feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION).is_empty());
    }

    #[rstest]
    fn reserved_paths_skip_files_left_in_the_directory() {
        let temp_dir = TempDir::new().unwrap();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(5))),
            RotationConfig::NoRotation,
            None,
            None,
        );
        let sealed = temp_dir.path().join("trades").join("trades_5.feather");
        let partial = temp_dir
            .path()
            .join("trades")
            .join("trades_5-1.feather.partial");
        let refused = temp_dir
            .path()
            .join("trades")
            .join("trades_5-2.feather.refused");
        let held = temp_dir
            .path()
            .join("trades")
            .join("trades_5-3.feather.held");
        fs::create_dir_all(sealed.parent().unwrap()).unwrap();
        fs::write(&sealed, b"sealed").unwrap();
        fs::write(&partial, b"partial").unwrap();
        fs::write(&refused, b"refused").unwrap();
        fs::write(&held, b"held").unwrap();

        let path = writer.reserve_writer_path(NautilusDataType::TradeTick.into());

        assert_eq!(
            path.path,
            temp_dir.path().join("trades").join("trades_5-4.feather")
        );
        assert_eq!(fs::read(&sealed).unwrap(), b"sealed");
        assert_eq!(fs::read(&partial).unwrap(), b"partial");
        assert_eq!(fs::read(&refused).unwrap(), b"refused");
        assert_eq!(fs::read(&held).unwrap(), b"held");
    }

    #[rstest]
    #[case::same_time(vec![5; 32])]
    #[case::clock_rewinds(vec![5, 3, 5])]
    #[case::clock_advances_then_rewinds(vec![5, 7, 5, 7])]
    fn path_reservations_are_bounded_after_files_are_deleted(#[case] timestamps: Vec<u64>) {
        let temp_dir = TempDir::new().unwrap();
        let time = Arc::new(AtomicU64::new(0));
        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::clone(&time)),
            RotationConfig::NoRotation,
            None,
            None,
        );
        let mut paths = HashSet::new();

        for timestamp in &timestamps {
            time.store(*timestamp, Ordering::Relaxed);
            writer.write(quote_at(1)).unwrap();
            writer.close().unwrap();
            let path = feather_files(temp_dir.path(), FEATHER_EXTENSION).remove(0);
            assert!(paths.insert(path.clone()));
            fs::remove_file(path).unwrap();
        }

        assert_eq!(paths.len(), timestamps.len());
        assert_eq!(writer.path_sequences.len(), 1);
    }

    #[rstest]
    fn test_close() {
        let temp_dir = TempDir::new().unwrap();
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            clock,
            RotationConfig::NoRotation,
            None,
            None,
        );

        let quote = QuoteTick::new(
            InstrumentId::from("AUD/USD.SIM"),
            Price::from("1.0"),
            Price::from("1.0"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(1000),
            UnixNanos::from(1000),
        );

        writer.write(quote).unwrap();
        assert!(!writer.writers.is_empty());

        writer.close().unwrap();
        assert!(writer.writers.is_empty());
    }

    #[rstest]
    fn test_write_data_orderbook_deltas() {
        let temp_dir = TempDir::new().unwrap();
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            clock,
            RotationConfig::NoRotation,
            None,
            None,
        );

        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let delta1 = OrderBookDelta::clear(
            instrument_id,
            0,
            UnixNanos::from(1000),
            UnixNanos::from(1000),
        );
        let delta2 = OrderBookDelta::clear(
            instrument_id,
            0,
            UnixNanos::from(2000),
            UnixNanos::from(2000),
        );

        let deltas = OrderBookDeltas::new(instrument_id, vec![delta1, delta2]);
        // Test writing OrderBookDeltas via write_data
        writer
            .write_data(Data::BookDeltas(Box::new(deltas)))
            .unwrap();
        writer.flush().unwrap();
    }

    #[rstest]
    fn feather_writer_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<FeatherWriter>();
        assert_send::<WriterClock>();
    }

    #[rstest]
    fn writer_clock_test_source_reads_shared_atomic() {
        let shared = Arc::new(AtomicU64::new(7));
        let clock = WriterClock::Test(Arc::clone(&shared));
        assert_eq!(clock.timestamp_ns(), UnixNanos::from(7));

        shared.store(42, Ordering::Relaxed);
        assert_eq!(clock.timestamp_ns(), UnixNanos::from(42));
    }

    #[rstest]
    fn writer_clock_from_shared_clock_wires_test_clock() {
        let test_clock = Rc::new(RefCell::new(VirtualClock::new()));
        test_clock
            .borrow_mut()
            .advance_time(UnixNanos::from(42), true);
        let clock: Rc<RefCell<dyn Clock>> = test_clock.clone();

        let (writer_clock, shared) = WriterClock::from_shared_clock(&clock);
        let shared = shared.expect("non-live clocks must return a shared atomic");

        // Seeded with the source clock's current time
        assert_eq!(writer_clock.timestamp_ns(), UnixNanos::from(42));

        // Bridge refresh: advancing the source clock and storing into the atomic
        // is what the PyO3 wrapper does before each forwarded call
        test_clock
            .borrow_mut()
            .advance_time(UnixNanos::from(99), true);
        shared.store(clock.borrow().timestamp_ns().as_u64(), Ordering::Relaxed);
        assert_eq!(writer_clock.timestamp_ns(), UnixNanos::from(99));
    }

    #[rstest]
    fn writer_clock_from_shared_clock_live_clock_is_live() {
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(LiveClock::new(None)));

        let (writer_clock, shared) = WriterClock::from_shared_clock(&clock);

        assert!(matches!(writer_clock, WriterClock::Live));
        assert!(shared.is_none());
    }

    #[rstest]
    #[cfg(unix)]
    fn failed_seal_of_a_removed_file_reports_the_error_and_publishes_nothing() {
        let temp_dir = TempDir::new().unwrap();
        let (sealed_tx, sealed_rx) = std::sync::mpsc::channel();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            None,
        )
        .with_sealed_sender(sealed_tx);
        writer
            .write(QuoteTick::new(
                InstrumentId::from("AUD/USD.SIM"),
                Price::from("1.0"),
                Price::from("1.1"),
                Quantity::from("1000"),
                Quantity::from("1000"),
                UnixNanos::from(1_000),
                UnixNanos::from(1_000),
            ))
            .unwrap();

        // Removing the open partial file makes the seal's rename fail after the stream finishes
        let partial = feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION);
        fs::remove_file(&partial[0]).unwrap();

        let error = writer.close().unwrap_err();

        assert_eq!(error.to_string(), "No such file or directory (os error 2)");
        assert!(writer.is_closed());
        assert!(feather_files(temp_dir.path(), FEATHER_EXTENSION).is_empty());
        assert_eq!(
            sealed_rx.try_iter().collect::<Vec<_>>(),
            Vec::<PathBuf>::new()
        );
    }

    #[rstest]
    #[cfg(target_os = "linux")]
    fn failed_seal_recovers_the_batches_that_reached_the_file() {
        let temp_dir = TempDir::new().unwrap();
        let (sealed_tx, sealed_rx) = std::sync::mpsc::channel();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            Some(0),
        )
        .with_sealed_sender(sealed_tx);

        writer.write(quote_at(1)).unwrap();
        writer.flush().unwrap();
        writer.write(quote_at(2)).unwrap();

        // Route the open stream to a device that reports a full disk, so sealing it fails
        let (path, file) = writer.writers.iter_mut().next().unwrap();
        let sealed = path.path.clone();
        let full = OpenOptions::new().write(true).open("/dev/full").unwrap();
        file.writer =
            StreamWriter::try_new(CountingWriter::new(BufWriter::new(full)), &file.schema).unwrap();

        let error = writer.close().unwrap_err();

        assert_eq!(
            error.to_string(),
            "Io error: No space left on device (os error 28)"
        );
        assert!(writer.is_closed());
        assert!(feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION).is_empty());
        assert_eq!(read_quotes(&sealed), quotes_at(&[1]));
        assert_eq!(sealed_rx.try_iter().collect::<Vec<_>>(), vec![sealed]);
    }

    #[rstest]
    #[case::nothing_flushed(false, vec![3])]
    #[case::batch_flushed(true, vec![1, 3])]
    #[cfg(target_os = "linux")]
    fn failed_flush_recovers_the_abandoned_file_and_next_write_opens_a_new_one(
        #[case] flushed: bool,
        #[case] expected: Vec<u64>,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let (sealed_tx, sealed_rx) = std::sync::mpsc::channel();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            Some(0),
        )
        .with_sealed_sender(sealed_tx);

        writer.write(quote_at(1)).unwrap();

        if flushed {
            writer.flush().unwrap();
        }

        writer.write(quote_at(2)).unwrap();

        // Route the open stream to a device that reports a full disk on every write
        let (abandoned, file) = writer.writers.iter_mut().next().unwrap();
        let abandoned = abandoned.clone();
        let full = OpenOptions::new().write(true).open("/dev/full").unwrap();
        file.writer =
            StreamWriter::try_new(CountingWriter::new(BufWriter::new(full)), &file.schema).unwrap();

        let error = writer.flush().unwrap_err();
        writer.write(quote_at(3)).unwrap();
        writer.close().unwrap();

        let mut recovered = feather_files(temp_dir.path(), FEATHER_EXTENSION)
            .iter()
            .flat_map(|path| read_quotes(path))
            .collect::<Vec<_>>();
        recovered.sort_by_key(HasTsInit::ts_init);

        // Quote 2 was buffered when the flush failed, and the full device also fails the writer's
        // drop-time flush, so it reaches no file
        assert_eq!(
            error.to_string(),
            "Io error: No space left on device (os error 28)"
        );
        assert_eq!(abandoned.path.exists(), flushed);
        assert!(feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION).is_empty());
        assert_eq!(recovered, quotes_at(&expected));
        let mut notified = sealed_rx.try_iter().collect::<Vec<_>>();
        notified.sort();
        assert_eq!(notified, feather_files(temp_dir.path(), FEATHER_EXTENSION));
    }

    #[rstest]
    #[case::end_of_stream_marker(0, &[], vec![1, 2, 3], "")]
    #[case::no_end_of_stream_marker(8, &[], vec![1, 2, 3], "")]
    #[case::stray_bytes(8, &[0xFF, 0xFF], vec![1, 2, 3], "")]
    #[case::truncated_last_batch(9, &[], vec![1, 2], TORN_TAIL)]
    fn recovery_seals_complete_batches_and_drops_the_rest(
        #[case] cut: usize,
        #[case] stray: &[u8],
        #[case] expected: Vec<u64>,
        #[case] cause: &str,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let directory = temp_dir.path().join("recover");
        let partial = write_partial_file(&directory, &[1, 2, 3]);
        let mut staged = fs::read(&partial).unwrap();
        staged.truncate(staged.len() - cut);
        staged.extend_from_slice(stray);
        fs::write(&partial, &staged).unwrap();

        // The expected batches alone form this prefix, which ends before the end-of-stream marker
        let reference = fs::read(write_partial_file(
            &temp_dir.path().join("reference"),
            &expected,
        ))
        .unwrap();
        let complete = &reference[..reference.len() - 8];

        let warnings = recover_with_warnings(&directory);

        let sealed = partial.with_extension("");
        let dropped = staged.len() - complete.len();

        let tail = if dropped == 0 {
            String::new()
        } else {
            format!(", dropped {dropped} trailing byte(s){cause}")
        };

        assert!(!partial.exists());
        assert_eq!(fs::read(&sealed).unwrap(), complete);
        assert_eq!(read_quotes(&sealed), quotes_at(&expected));
        assert_eq!(
            warnings,
            vec![format!(
                "Recovered {} record batch(es) into Feather file {}{tail}",
                expected.len(),
                sealed.display()
            )],
        );
    }

    #[rstest]
    #[case::schema_only(0, "")]
    #[case::truncated_schema(1, TORN_TAIL)]
    fn recovery_removes_a_file_without_a_complete_batch(#[case] cut: u64, #[case] cause: &str) {
        let temp_dir = TempDir::new().unwrap();
        let partial = temp_dir.path().join("quotes_1.feather.partial");
        let file = File::create(&partial).unwrap();
        StreamWriter::try_new(&file, &QuoteTick::get_schema(None)).unwrap();
        file.set_len(file.metadata().unwrap().len() - cut).unwrap();
        drop(file);

        let warnings = recover_with_warnings(temp_dir.path());

        assert_eq!(fs::read_dir(temp_dir.path()).unwrap().count(), 0);
        assert_eq!(
            warnings,
            vec![format!(
                "Removed Feather file {} with no complete record batch{cause}",
                partial.display()
            )],
        );
    }

    #[rstest]
    fn recovery_leaves_a_file_with_an_unreadable_tail() {
        let temp_dir = TempDir::new().unwrap();
        let partial = write_partial_file(temp_dir.path(), &[1, 2]);

        // A continuation marker followed by a negative metadata length is corrupt, not cut short
        let mut staged = fs::read(&partial).unwrap();
        staged.truncate(staged.len() - 8);
        staged.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0xf0, 0xff, 0xff, 0xff]);
        fs::write(&partial, &staged).unwrap();

        let warnings = recover_with_warnings(temp_dir.path());

        assert_eq!(fs::read(&partial).unwrap(), staged);
        assert_eq!(
            warnings,
            vec![format!(
                "Failed to recover Feather file {}: Parser error: Invalid metadata length: -16",
                partial.display()
            )],
        );
    }

    #[rstest]
    #[cfg(unix)]
    fn recovery_leaves_partial_file_symlinks_untouched() {
        let temp_dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let partial = write_partial_file(outside.path(), &[1, 2]);
        let original = fs::read(&partial).unwrap();
        let link = temp_dir.path().join("quotes_0.feather.partial");
        std::os::unix::fs::symlink(&partial, &link).unwrap();

        recover_partial_feather_files(temp_dir.path());

        assert_eq!(fs::read(&partial).unwrap(), original);
        assert_eq!(fs::read_link(&link).unwrap(), partial);
        assert!(!link.with_extension("").exists());
        assert!(!partial.with_extension("").exists());
    }

    #[rstest]
    #[cfg(unix)]
    fn recovery_continues_after_a_file_it_cannot_recover() {
        let temp_dir = TempDir::new().unwrap();
        let run = temp_dir.path().join("run");
        let partial = write_partial_file(&run, &[1]);

        let unrecoverable = temp_dir.path().join("bad.feather.partial");
        std::os::unix::fs::symlink(&run, &unrecoverable).unwrap();

        let warnings = recover_with_warnings(temp_dir.path());

        let sealed = partial.with_extension("");
        assert_eq!(read_quotes(&sealed), quotes_at(&[1]));
        assert_eq!(
            warnings,
            vec![
                format!(
                    "Failed to recover Feather file {}: Partial Feather path must be a regular file: {}",
                    unrecoverable.display(),
                    unrecoverable.display(),
                ),
                format!(
                    "Recovered 1 record batch(es) into Feather file {}, dropped 8 trailing byte(s)",
                    sealed.display()
                ),
            ],
        );
    }

    // A crash during a promotion seal can leave the copy it made of a file's newest rows
    fn write_held_copy(owner: &Path, timestamps: &[u64]) -> PathBuf {
        let scratch = TempDir::new().unwrap();
        let held = owner.with_extension(FEATHER_HELD_EXTENSION);
        fs::create_dir_all(owner.parent().unwrap()).unwrap();
        fs::copy(write_partial_file(scratch.path(), timestamps), &held).unwrap();
        held
    }

    #[rstest]
    #[case::before_the_cut(Some([1, 2].as_slice()), FEATHER_PARTIAL_EXTENSION, vec![vec![1, 2]])]
    #[case::after_the_cut(Some([1].as_slice()), FEATHER_PARTIAL_EXTENSION, vec![vec![1], vec![2]])]
    #[case::after_the_seal(Some([1].as_slice()), FEATHER_EXTENSION, vec![vec![1], vec![2]])]
    #[case::after_promotion_deleted_the_file(None, FEATHER_EXTENSION, vec![vec![2]])]
    #[case::before_owner_write(Some([].as_slice()), FEATHER_PARTIAL_EXTENSION, vec![vec![2]])]
    fn recovery_keeps_the_rows_of_a_held_copy_once(
        #[case] owner_rows: Option<&[u64]>,
        #[case] owner_extension: &str,
        #[case] expected: Vec<Vec<u64>>,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let owner = temp_dir.path().join("quotes").join("quotes_0.feather");

        match owner_rows {
            Some([]) => {
                fs::create_dir_all(owner.parent().unwrap()).unwrap();
                File::create(owner.with_extension(owner_extension)).unwrap();
            }
            Some(rows) => {
                let partial = write_partial_file(temp_dir.path(), rows);
                fs::rename(partial, owner.with_extension(owner_extension)).unwrap();
            }
            None => {}
        }

        write_held_copy(&owner, &[2]);
        recover_partial_feather_files(temp_dir.path());

        let empty_owner = owner_rows
            .filter(|rows| rows.is_empty())
            .map(|_| owner.with_extension(FEATHER_PARTIAL_EXTENSION));

        assert_eq!(sealed_timestamps(temp_dir.path()), expected);
        assert!(feather_files(temp_dir.path(), FEATHER_HELD_EXTENSION).is_empty());
        assert_eq!(
            feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION),
            empty_owner.into_iter().collect::<Vec<_>>()
        );
    }

    // A writer creates the copy empty before it locks it
    #[rstest]
    fn recovery_leaves_an_empty_held_copy() {
        let temp_dir = TempDir::new().unwrap();
        let owner = temp_dir.path().join("quotes").join("quotes_0.feather");
        let held = owner.with_extension(FEATHER_HELD_EXTENSION);
        fs::create_dir_all(owner.parent().unwrap()).unwrap();
        File::create(&held).unwrap();

        let warnings = recover_with_warnings(temp_dir.path());

        assert_eq!(
            feather_files(temp_dir.path(), FEATHER_HELD_EXTENSION),
            vec![held]
        );
        assert_eq!(warnings, Vec::<String>::new());
    }

    // A crash before the copy reaches disk leaves it empty, with every row still in the file
    #[rstest]
    fn recovery_seals_the_file_of_an_empty_held_copy() {
        let temp_dir = TempDir::new().unwrap();
        let owner = temp_dir.path().join("quotes").join("quotes_0.feather");
        let partial = write_partial_file(temp_dir.path(), &[1, 2]);
        fs::rename(partial, owner.with_extension(FEATHER_PARTIAL_EXTENSION)).unwrap();
        File::create(owner.with_extension(FEATHER_HELD_EXTENSION)).unwrap();

        recover_partial_feather_files(temp_dir.path());
        recover_partial_feather_files(temp_dir.path());

        assert_eq!(sealed_timestamps(temp_dir.path()), vec![vec![1, 2]]);
    }

    // Another process recovering the run can hold the copy, and the file waits for it, so it is
    // not promoted while the copy may still hold its rows.
    #[rstest]
    #[case::held(FEATHER_HELD_EXTENSION)]
    #[case::owner(FEATHER_PARTIAL_EXTENSION)]
    fn recovery_leaves_the_pair_while_either_file_is_locked(#[case] extension: &str) {
        let temp_dir = TempDir::new().unwrap();
        let owner = temp_dir.path().join("quotes").join("quotes_0.feather");
        let partial = write_partial_file(temp_dir.path(), &[1, 2]);
        fs::rename(partial, owner.with_extension(FEATHER_PARTIAL_EXTENSION)).unwrap();
        write_held_copy(&owner, &[2]);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(owner.with_extension(extension))
            .unwrap();
        lock.lock().unwrap();

        recover_partial_feather_files(temp_dir.path());
        let sealed_while_locked = sealed_timestamps(temp_dir.path());
        drop(lock);
        recover_partial_feather_files(temp_dir.path());

        assert_eq!(sealed_while_locked, Vec::<Vec<u64>>::new());
        assert_eq!(sealed_timestamps(temp_dir.path()), vec![vec![1, 2]]);
        assert!(feather_files(temp_dir.path(), FEATHER_HELD_EXTENSION).is_empty());
    }

    #[rstest]
    #[cfg(unix)]
    fn recovery_rejects_a_lock_on_a_replaced_partial_file() {
        let directory = TempDir::new().unwrap();
        let partial = directory.path().join("quotes.feather.partial");
        let stale = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&partial)
            .unwrap();
        fs::remove_file(&partial).unwrap();
        fs::write(&partial, b"replacement").unwrap();

        let locked = lock_recovery_file(stale, &partial).unwrap();

        assert!(locked.is_none());
        assert_eq!(fs::read(&partial).unwrap(), b"replacement");
    }

    #[rstest]
    fn recovery_reads_a_partial_that_was_empty_at_enumeration() {
        let directory = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let partial = directory.path().join("quotes_0.feather.partial");
        File::create(&partial).unwrap();

        let entry = fs::read_dir(directory.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(entry.metadata().unwrap().len(), 0);

        let flushed = write_partial_file(scratch.path(), &[1, 2]);
        fs::copy(flushed, &partial).unwrap();

        let partial_suffix = format!(".{FEATHER_PARTIAL_EXTENSION}");
        let held_suffix = format!(".{FEATHER_HELD_EXTENSION}");
        recover_staged_entry(&entry, &partial, &partial_suffix, &held_suffix);

        assert_eq!(sealed_timestamps(directory.path()), vec![vec![1, 2]]);
        assert!(!partial.exists());
    }

    #[rstest]
    fn recovery_leaves_open_and_empty_files() {
        let temp_dir = TempDir::new().unwrap();

        let mut writer = FeatherWriter::new(
            temp_dir.path().join("open"),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            Some(0),
        );
        writer.write(quote_at(1)).unwrap();
        writer.flush().unwrap();

        // Windows locks block reads through other handles, so the open file is compared by length
        let open = feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION).remove(0);
        let open_len = fs::metadata(&open).unwrap().len();
        let empty = temp_dir.path().join("empty.feather.partial");
        File::create(&empty).unwrap();

        recover_partial_feather_files(temp_dir.path());

        let partial = feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION);
        let open_len_after = fs::metadata(&open).unwrap().len();
        writer.close().unwrap();

        assert_eq!(partial, vec![empty, open.clone()]);
        assert_eq!(open_len_after, open_len);
        assert_eq!(read_quotes(&open.with_extension("")), quotes_at(&[1]));
    }

    #[rstest]
    fn size_rotation_in_mixed_identifier_batch_seals_the_shared_file_once() {
        let temp_dir = TempDir::new().unwrap();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::Size { max_size: 1 },
            None,
            None,
        );

        let quotes = ["AUD/USD.SIM", "EUR/USD.SIM"]
            .map(|instrument_id| {
                QuoteTick::new(
                    InstrumentId::from(instrument_id),
                    Price::from("1.0"),
                    Price::from("1.1"),
                    Quantity::from("1000"),
                    Quantity::from("1000"),
                    UnixNanos::from(1),
                    UnixNanos::from(1),
                )
            })
            .to_vec();

        // The first identifier group fills the shared quotes file; the second shares its
        // `ts_init`, so it joins the full file instead of opening the next
        writer.write_batch(quotes).unwrap();

        assert_eq!(writer.writers.len(), 1);
        assert!(feather_files(temp_dir.path(), FEATHER_EXTENSION).is_empty());

        writer.close().unwrap();

        let sealed = feather_files(temp_dir.path(), FEATHER_EXTENSION);
        assert_eq!(sealed.len(), 1);
        assert!(feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION).is_empty());
        assert_eq!(
            identifiers_from_record_batches(&read_feather_batches(&sealed[0])).unwrap(),
            vec!["AUD/USD.SIM".to_string(), "EUR/USD.SIM".to_string()],
        );
    }

    // A full file is sealed when the next row with a later `ts_init` arrives, which opens the
    // next file; the last full file waits for close
    #[rstest]
    fn size_rotation_seals_each_full_file_before_the_next_later_row() {
        let temp_dir = TempDir::new().unwrap();
        let shared_clock = Arc::new(AtomicU64::new(0));

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::clone(&shared_clock)),
            RotationConfig::Size { max_size: 1 },
            None,
            Some(1),
        );

        for ts in [1_000, 2_000] {
            shared_clock.store(ts * 1_000_000, Ordering::Relaxed);
            writer
                .write(QuoteTick::new(
                    InstrumentId::from("AUD/USD.SIM"),
                    Price::from("1.0"),
                    Price::from("1.0"),
                    Quantity::from("1000"),
                    Quantity::from("1000"),
                    UnixNanos::from(ts),
                    UnixNanos::from(ts),
                ))
                .unwrap();
        }

        assert_eq!(sealed_timestamps(temp_dir.path()), vec![vec![1_000]]);
        assert_eq!(writer.writers.len(), 1);

        writer.close().unwrap();

        assert!(writer.writers.is_empty());
        assert_eq!(
            sealed_timestamps(temp_dir.path()),
            vec![vec![1_000], vec![2_000]]
        );
        assert!(feather_files(temp_dir.path(), FEATHER_PARTIAL_EXTENSION).is_empty());
    }

    #[rstest]
    #[case(
        "FeatherMissingTimestamp",
        Schema::empty(),
        "registered without an Arrow schema containing ts_init"
    )]
    #[case(
        "FeatherLegacyTimestamp",
        Schema::new(vec![Field::new("ts_init", DataType::UInt64, false)]),
        "registered with ts_init as UInt64",
    )]
    fn test_custom_writer_path_rejects_unqueryable_schema(
        #[case] type_name: &str,
        #[case] schema: Schema,
        #[case] expected_error: &str,
    ) {
        nautilus_model::data::registry::ensure_arrow_registered(
            type_name,
            Arc::new(schema),
            Box::new(|_| unreachable!("writer creation does not encode data")),
            Box::new(|_, _| unreachable!("writer creation does not decode data")),
        )
        .unwrap();

        let temp_dir = TempDir::new().unwrap();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            None,
        );

        for _ in 0..2 {
            let error = writer.get_writer_path_custom(type_name).unwrap_err();

            assert!(error.to_string().contains(expected_error));
            assert!(writer.writers.is_empty());
            assert!(writer.path_sequences.is_empty());
        }
    }

    #[rstest]
    #[cfg(feature = "python")]
    fn test_write_custom_data_round_trip() {
        use std::sync::Arc;

        use nautilus_model::{
            data::{CustomData, Data, DataType},
            identifiers::InstrumentId,
        };
        use nautilus_serialization::{
            arrow::custom::CustomDataDecoder, ensure_custom_data_registered,
        };

        use crate::test_data::RustTestCustomData;

        ensure_custom_data_registered::<RustTestCustomData>();

        let temp_dir = TempDir::new().unwrap();
        let clock = WriterClock::Test(Arc::new(AtomicU64::new(0)));

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            clock,
            RotationConfig::NoRotation,
            None,
            None,
        );

        let instrument_id = InstrumentId::from("RUST.TEST");
        let data_type = DataType::new("RustTestCustomData", None, Some(instrument_id.to_string()));

        let original = RustTestCustomData {
            instrument_id,
            value: 1.23,
            flag: true,
            ts_event: UnixNanos::from(1000),
            ts_init: UnixNanos::from(1000),
        };

        let custom = CustomData::new(Arc::new(original.clone()), data_type);

        writer
            .write_data(Data::Custom(custom))
            .expect("write_data CustomData");
        writer.close().expect("close");

        let prefix = temp_dir
            .path()
            .join("data")
            .join("custom")
            .join("RustTestCustomData");
        let files = feather_files(&prefix, FEATHER_EXTENSION);
        let batch = read_feather_batches(&files[0]).remove(0);
        let metadata = batch.schema_ref().metadata().into();
        let decoded =
            CustomDataDecoder::decode_data_batch(&metadata, batch).expect("decode_data_batch");
        assert_eq!(decoded.len(), 1);

        if let Data::Custom(decoded_custom) = &decoded[0] {
            assert_eq!(decoded_custom.data_type.type_name(), "RustTestCustomData");
            let rust: &RustTestCustomData = decoded_custom
                .data
                .as_any()
                .downcast_ref::<RustTestCustomData>()
                .expect("RustTestCustomData");
            assert_eq!(rust, &original);
        } else {
            panic!("Expected Data::Custom");
        }
    }

    #[rstest]
    #[cfg(feature = "python")]
    fn test_write_custom_data_reuses_writer_until_rotation() {
        use nautilus_model::data::{CustomData, DataType};
        use nautilus_serialization::ensure_custom_data_registered;

        use crate::test_data::RustTestCustomData;

        ensure_custom_data_registered::<RustTestCustomData>();
        let temp_dir = TempDir::new().unwrap();

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            None,
        );
        let instrument_id = InstrumentId::from("RUST.TEST");
        let data_type = DataType::new("RustTestCustomData", None, Some(instrument_id.to_string()));

        for (ts, value) in [(1_000, 1_000.0), (2_000, 2_000.0)] {
            writer
                .write_data(Data::Custom(CustomData::new(
                    Arc::new(RustTestCustomData {
                        instrument_id,
                        value,
                        flag: true,
                        ts_event: UnixNanos::from(ts),
                        ts_init: UnixNanos::from(ts),
                    }),
                    data_type.clone(),
                )))
                .unwrap();
        }

        assert_eq!(writer.get_current_file_info().len(), 1);
        writer.close().unwrap();

        let prefix = temp_dir
            .path()
            .join("data")
            .join("custom")
            .join("RustTestCustomData");
        let files = feather_files(&prefix, FEATHER_EXTENSION);
        assert_eq!(files.len(), 1);
        let rows = read_feather_batches(&files[0])
            .iter()
            .map(RecordBatch::num_rows)
            .sum::<usize>();
        assert_eq!(rows, 2);
    }

    #[custom_data]
    struct JsonOnlyCustomData {
        value: u64,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    }

    fn json_only_custom_data() -> CustomData {
        CustomData::new(
            Arc::new(JsonOnlyCustomData {
                value: 7,
                ts_event: UnixNanos::from(1_000),
                ts_init: UnixNanos::from(2_000),
            }),
            CustomDataType::new("JsonOnlyCustomData", None, Some("RUST.TEST".to_string())),
        )
    }

    #[derive(Clone, Copy, Debug)]
    enum CustomWritePath {
        Data,
        DataBatch,
        MessageBus,
    }

    #[rstest]
    #[case::write_data(CustomWritePath::Data)]
    #[case::write_data_batch(CustomWritePath::DataBatch)]
    #[case::write_any_message(CustomWritePath::MessageBus)]
    fn test_write_custom_data_skips_excluded_type_without_arrow_encoding(
        #[case] path: CustomWritePath,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            Some(HashSet::from([NautilusDataType::QuoteTick.into()])),
            None,
        );
        let custom = json_only_custom_data();

        let written = match path {
            CustomWritePath::Data => writer.write_data(Data::Custom(custom)).map(|()| true),
            CustomWritePath::DataBatch => writer
                .write_data_batch(vec![Data::Custom(custom)])
                .map(|()| true),
            CustomWritePath::MessageBus => writer.write_any_message(&custom),
        }
        .map_err(|e| e.to_string());
        let flushed = writer.flush().map_err(|e| e.to_string());
        let closed = writer.close().map_err(|e| e.to_string());

        assert_eq!(written, Ok(true));
        assert_eq!(flushed, Ok(()));
        assert_eq!(closed, Ok(()));
        assert!(!temp_dir.path().join("data").join("custom").exists());
    }

    #[rstest]
    fn test_write_custom_data_without_arrow_encoding_fails_when_included() {
        let temp_dir = TempDir::new().unwrap();
        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            None,
        );

        let error = writer
            .write_data(Data::Custom(json_only_custom_data()))
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Custom data type \"JsonOnlyCustomData\" is not registered for Arrow"
        );
        assert!(writer.writers.is_empty());
    }

    #[rstest]
    #[case::excluded_identifier("OTHER.TEST", Ok(()))]
    #[case::included_identifier(
        "RUST.TEST",
        Err("Custom data type \"JsonOnlyCustomData\" is not registered for Arrow")
    )]
    fn test_write_custom_data_filters_identifier_before_arrow_encoding(
        #[case] allowed_identifier: &str,
        #[case] expected: Result<(), &str>,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let custom = json_only_custom_data();
        let mut filter = WriterRecordFilter::new();
        filter.insert(
            NautilusDataType::Custom {
                type_name: custom.data.type_name().to_string(),
            },
            Some(vec![allowed_identifier.to_string()]),
        );

        let mut writer = FeatherWriter::new(
            temp_dir.path().to_path_buf(),
            WriterClock::Test(Arc::new(AtomicU64::new(0))),
            RotationConfig::NoRotation,
            None,
            None,
        )
        .with_record_filter(Some(filter));

        let written = writer.write_any_message(&custom).map_err(|e| e.to_string());
        let flushed = writer.flush().map_err(|e| e.to_string());

        let expected = expected.map_err(str::to_owned);
        assert_eq!(written, expected.clone().map(|()| true));
        assert_eq!(flushed, expected);
        assert!(!temp_dir.path().join("data").join("custom").exists());
    }
}
