# Stream Data Into a Parquet Catalog

Use the Parquet streaming writer to stage live or backtest records in Feather and promote them into
queryable catalog files. Direct `ParquetDataCatalog.write_*` calls write catalog data without this
staging lifecycle.

## Configure the writer

Give `StreamingConfig` a local `writer_path` for the Feather files and a `catalog` to promote them
into. Without a `catalog`, the writer keeps only the Feather files for manual conversion.

```python
from nautilus_trader.config import BacktestEngineConfig
from nautilus_trader.persistence import DataCatalogConfig
from nautilus_trader.persistence import StreamingConfig

streaming = StreamingConfig(
    writer_path="./stream",
    catalog=DataCatalogConfig(path="./catalog"),
    promotion_interval_ms=5_000,
    promote_on_close=True,
    delete_feather_after_promotion=False,
)
engine_config = BacktestEngineConfig(streaming=streaming)
```

Pass `engine_config` as the `engine` argument to `BacktestRunConfig`. The runtime owns the sink: a backtest closes it
when the run ends, and a live node flushes it on stop and closes it on dispose, so events processed during shutdown are
still staged. Run data stages under `<writer_path>/<backtest|sandbox|live>/<instance_id>`, which must be
local because the writer appends to open files.

To stage files on a Windows network share, use `\\server\share\stream` or its equivalent
`file:////server/share/stream` for `writer_path`. Both forms resolve to the same run directory.
The `file://server/share/stream` form resolves relative to the working directory on Windows.
When `replace_existing=True`, the writer clears that run directory before staging.
For a `localhost` share, give the Parquet writer the local disk path behind the share.
The writer rejects a `localhost` UNC target before clearing an existing run directory.

The catalog holds the promoted data used by queries and can be local or remote, such as
`DataCatalogConfig(path="bucket/catalog", fs_protocol="s3")`. The catalog's `catalog_backend`
selects the writer that promotes into it. The Parquet writer creates a missing local catalog
directory. To query a catalog on a Windows network share, map the share to a drive letter and use
the drive path in `DataCatalogConfig.path`.

| Setting                          | Default | Meaning                                                   |
| -------------------------------- | ------- | --------------------------------------------------------- |
| `flush_interval_ms`              | 1000    | Positive interval in milliseconds, checked on writes.     |
| `replace_existing`               | `false` | Keep the existing run directory when opening the writer.  |
| `promotion_interval_ms`          | Unset   | No interval-based promotion; must be positive when set.   |
| `promote_on_close`               | `true`  | Promote staged files when the sink closes.                |
| `delete_feather_after_promotion` | `false` | Retain source Feather files after a successful promotion. |
| `use_ts_event_for_ts_init`       | `false` | Preserve initialization timestamps during promotion.      |

The runtime validates the config before it opens the writer. Without a `catalog`,
`promotion_interval_ms` must be unset, and `delete_feather_after_promotion` and
`use_ts_event_for_ts_init` must be false.

To stage runs inside the catalog directory, set `writer_path` and the catalog `path` to the same
local directory. `ParquetDataCatalog.convert_stream_to_data()` writes into the catalog it is opened
on, so manual conversion of a run staged elsewhere writes into a catalog opened at `writer_path`.
For manual conversion on a Windows network share, map the share to a drive letter and pass the
drive path to `ParquetDataCatalog`.

### Rotate files

`rotation_config` seals a type's open file and starts a new one by size, by interval, or on a
schedule. The default, `RotationConfig.no_rotation()`, seals files only for promotion and close.

```python
from nautilus_trader.persistence import RotationConfig

RotationConfig.size(134_217_728)
RotationConfig.interval(3_600_000_000_000)
RotationConfig.scheduled_dates(
    86_400_000_000_000,
    1_800_000_000_000,
    timezone="America/New_York",
)
```

`scheduled_dates` takes an interval duration in nanoseconds and a time of day in nanoseconds since
midnight, in its IANA `timezone`, which defaults to `UTC`. Sizes and intervals must be positive.

Rotation follows the rows' `ts_init` rather than the wall clock. A file's first row sets its boundary:
one interval after its `ts_init`, or the next scheduled time after it. The first row at or after the
boundary opens the next file. Size rotation is deferred: a file that reaches its size limit stays open
until a row with a later `ts_init` arrives, and that row opens the next file. A row whose `ts_init` is
not later than the open file's latest row stays in that file whatever rotation is due, and rows
written in one batch share one decision, so rotation never splits rows with the same `ts_init`.
This holds only while each staged type's `ts_init` does not decrease, across all of its identifiers.
Rotation compares a row with the open file alone, so a late row at or before a sealed file's last
`ts_init` lands in a later file, which can then overlap the sealed file's interval and fail promotion.

Feather replay, conversion, and promotion accept up to 256 MiB of stored data per file.
The example rotates at 128 MiB to leave room for rows that extend the file past the rotation threshold.
Use a smaller threshold if batches or groups sharing one `ts_init` can fill that headroom.

Interval-based promotion follows `ts_init` as well. It seals each open file except the rows at the
file's latest `ts_init`, which a later row can still share: they move to the next file and stay
staged until a row with a later `ts_init` arrives or the writer closes, so rows sharing a `ts_init`
reach the catalog together. If a file holds only the latest group, each promotion tick writes its
buffered rows to disk and leaves the file open. The writer retains the latest rows that follow
earlier rows in memory so promotion can move them. Once 10,000 such rows accumulate, they move
to the next file at once and the file of earlier rows is sealed. This also holds only while
each staged type's `ts_init` does not decrease: after a late row, promotion seals the whole file until
a row with a later `ts_init` arrives. With `use_ts_event_for_ts_init=True`, the catalog orders rows
by `ts_event`, which rows staged under different `ts_init` values can share, so promotion seals
every open file whole.

Close and explicit seals, such as the Rust `FeatherWriter::seal`, seal every open file, so a row
written afterward with the same `ts_init` as a sealed file's last row starts the next file. Unless
the later rows are exact bar replays, promotion rejects the overlapping catalog interval and sets
that source aside.

## Understand query visibility

The shared writer core owns filtering, Feather file appends, rotation, and promotion scheduling.
The Parquet backend converts sealed files and records replay identities for completed promotions.

```mermaid
flowchart LR
    Event[Matching event] --> Open[Open .feather.partial file]
    Open --> Seal[Seal on rotation, promotion, or close]
    Seal --> Stage[Sealed .feather files]
    Stage --> Trigger{Promotion triggered?}
    Trigger -->|No| Retain[Retain staged files]
    Trigger -->|Yes| Commit[Write catalog files]
    Commit --> Query[Catalog queries]
    Commit --> Cleanup[Optional source cleanup]
```

Each data or record type stages one open file under the run folder, and instruments stage one file
per instrument class. Rows of every identifier share their type's file and carry an `identifier`
column, which promotion uses to write each identifier's catalog directory. Promotion then drops the
column, so promoted files have the same schema as files written directly to the catalog.

A flush appends the records buffered since the previous flush to the open file without starting a new
file. The writer checks `flush_interval_ms` on writes. It starts no separate flush timer, so a quiet
stream can leave rows buffered beyond that interval. Promotion first seals the open files, so each promotion takes the
records written so far, apart from those interval promotion holds back; it does not promise immediate
catalog visibility. With no promotion interval,
records remain staged until close-time promotion or manual conversion. Queries see the records after
promotion succeeds.

A positive interval starts a wall-clock promotion timer for a live clock, including quiet periods.
Backtests use their supplied test clock and check the interval during write or flush operations;
advancing simulated time alone does not start an independent live timer. A flush can trigger promotion
when that interval is due. Closing waits for pending work and, by default, promotes remaining records.

## Retain and recover staged files

Keep `delete_feather_after_promotion=False` to retain the Feather source after successful promotion.
Enable it only when source cleanup is desired. Cleanup follows a successful commit; it is separate
from making catalog data queryable. Promotion identities prevent a repeated completed source from
being imported again. The active deletion policy also applies when a restarted writer finds an
identical source whose promotion is already recorded.

Use explicit close and handle its error. Dropping a writer only provides best-effort cleanup and is
not evidence of successful promotion. Python `LiveNode.dispose()` reports streaming writer close
errors after attempting teardown. If stopping the node or cleaning up Python clients also fails,
inspect the exception's `__cause__` for the close error.

If a promotion fails, preserve its staged files and investigate the error before retrying promotion.
With `promote_on_close=False`, closing can intentionally leave a completed
run staged for later conversion through `ParquetDataCatalog.convert_stream_to_data()`. Open the
catalog at `writer_path`. Pass the run directory name as a string for `instance_id` and select the
stored family with `data_type`. Repeat for each data or record type you need. To convert all staged
instrument classes, pass `NautilusDataType.Instrument` once. Conversion rejects individual instrument
class selectors. Pass the run's `environment`, such as `Environment.LIVE`, to convert a run outside
the default backtest folder.

Promotion sets aside a staged file whose rows overlap intervals already in the catalog: it renames
the file to `.feather.refused`, numbering the name when an earlier refused file holds it, and later
promotions skip it. The promotion that refuses a file fails and names it, and a writer starting on
the run warns with every refused file. While a refused file remains, the run manifest records the
run as `failed`, including when a writer reopens and closes the run. `read_live_run()` and
`read_backtest()` still return the refused rows. When only the catalog's own files overlap, the
staged file stays queued, so it promotes after the catalog is repaired. To retry a refused file,
resolve the overlap, stop the writer, and remove the file's `.refused` suffix. Reopen the same run
with `replace_existing=False` so the next configured interval or close-time promotion can pick it
up. A running writer does not rescan for restored files. `ParquetDataCatalog.convert_stream_to_data()`
can stop at an earlier retained file that overlaps data already in the catalog.

A writer holds an exclusive lock on each `.feather.partial` file until it seals the file, so a
crashed process leaves its open files unlocked. Recovery seals each unlocked regular partial file: it keeps
the complete record batches, drops any bytes after them with a warning, and renames the file to
`.feather`. It removes a partial file that has no complete record batch and leaves an empty one in
place. A read error other than a write cut short leaves the file for a later recovery pass.

To move a file's latest rows to the next file, promotion first copies them to a `.feather.held` file
named after it, then cuts them off the file and makes the copy the next file before sealing the
file. A crash in between leaves the copy, which recovery resolves together with its file: it removes
the copy while the file still ends at the copied rows' `ts_init`, and otherwise recovers it as a
`-held.feather` file of its own, so the rows reach the catalog once. A copy left empty, before any
row reached it, stays in place and its file is sealed. Recovery leaves both files alone while
another process holds either file.

Recovery runs when a streaming writer starts on the run folder, and when
`ParquetDataCatalog.read_backtest()`, `read_live_run()`, or `convert_stream_to_data()` reads the
run. A writer that gives up on a file after a failed append, flush, or seal tries to recover it at
once, so promotion includes the record batches that reached the file. When that recovery fails,
the writer logs the error and leaves the partial file for a later recovery pass.

Parquet promotion can write multiple destination files. It does not provide the snapshot transaction
or historical query pin of a transactional catalog backend. Coordinate readers if an application
requires all files from a promotion to become visible together.

### Overlapping schema-group intervals

Promotion groups restored Feather batches by identifier and by schema, including precision metadata.
Groups are split by schema rather than by time, so two groups for one identifier can share a
`ts_init` interval. One
Feather file produces two such groups when its records differ in schema, for example an empty order
book depth staged alongside a populated one for the same instrument. The catalog filename also
carries a hash of the promotion identity.

Within each Feather file, CLEAR-only batches with no side, zero or undefined price, zero size, and
order ID zero adopt the next nonempty order batch's precision for the same instrument before grouping.
Trailing CLEAR batches use the last preceding nonempty order batch's precision. If the file contains
only CLEAR rows for an instrument, their zero precision stays unchanged. Raw price and size values
stay unchanged; zero fields decode with the chosen precision, while an undefined price remains
undefined at precision zero.

Databento MBO CLEAR rows with an undefined price follow this rule, including CLEAR-only snapshots.

The catalog requires disjoint closed `ts_init` intervals per identifier directory. For bars, promotion
removes rows that exactly match all persisted rows at the same `ts_init`, including schema, precision
metadata, OHLCV, and `ts_event`. With `use_ts_event_for_ts_init=True`, `ts_init` is replaced with
`ts_event` before this comparison. The same OHLCV at a different `ts_init` is not a replay; promotion
still requires disjoint intervals. A differing bar at the same `ts_init` fails the interval check,
and its Feather source is retained.

Before writing one Feather file, promotion unifies groups whose precision metadata differs only by a zero precision and
whose zero-precision group has no decimal values. Promotion writes one file for the combined interval
and preserves source order among rows with equal `ts_init`, including nonadjacent batches with the
same schema.
Groups that still overlap, or that cannot be unified without changing decimal values, fail before
any catalog file from that Feather source is written. The staged Feather source is retained, and no
promotion identity is recorded for that source. Automatic promotion and
`ParquetDataCatalog.convert_stream_to_data()` plan each Feather file the same way. A storage error
after that check, or a later Feather file in the same run, can still leave files already written;
promotion is not a snapshot transaction. Automatic promotion skips sources whose successful
promotion it has already recorded.

See the [catalog guide](../concepts/data/catalog.md) for query and storage behavior and
[Parquet migration](migrate_parquet_catalog.md) for importing older catalogs.
