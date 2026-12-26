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

//! Core logger lifecycle, filtering, event formatting, and dispatch.

use std::{
    cell::RefCell,
    fmt::{Display, Write as _},
    io::{self, Write as _},
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::SendError,
    },
};
#[cfg(not(all(feature = "simulation", madsim)))]
use std::{
    sync::mpsc::{RecvTimeoutError, TryRecvError},
    time::{Duration, Instant},
};

use ahash::AHashMap;
use indexmap::IndexMap;
use log::{
    Level, LevelFilter, Log, STATIC_MAX_LEVEL,
    kv::{ToValue, Value},
    set_boxed_logger, set_max_level,
};
use nautilus_core::{
    UUID4, UnixNanos,
    datetime::unix_nanos_to_iso8601,
    time::{get_atomic_clock_realtime, get_atomic_clock_static},
};
use nautilus_model::identifiers::TraderId;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use smallvec::SmallVec;
use ustr::Ustr;

pub use super::config::LoggerConfig;
use super::{LOGGING_BYPASSED, LOGGING_GUARDS_ACTIVE, LOGGING_INITIALIZED, LOGGING_REALTIME};
#[cfg(not(all(feature = "simulation", madsim)))]
use crate::logging::writer::{FileWriter, LogWriter, StderrWriter, StdoutWriter};
use crate::{
    enums::{LogColor, LogLevel},
    logging::writer::FileWriterConfig,
};

#[cfg(not(all(feature = "simulation", madsim)))]
const LOGGING: &str = "logging";

// Bounds how long lines sit in the file buffer before reaching the OS (flush only, no fsync)
#[cfg(not(all(feature = "simulation", madsim)))]
const FILE_FLUSH_INTERVAL: Duration = Duration::from_millis(100);

// Queued events between flush deadline checks, amortizing the clock read under a backlog
#[cfg(not(all(feature = "simulation", madsim)))]
const FILE_FLUSH_CHECK_EVENTS: u32 = 256;

const KV_COLOR: &str = "color";
const KV_COMPONENT: &str = "component";
const LOG_FIELDS_INLINE_CAP: usize = 0;
const MAX_LEVEL_DISPLAY_LEN: usize = "ERROR".len();
const ANSI_BOLD_LEN: usize = "\x1b[1m".len();
const ANSI_RESET_LEN: usize = "\x1b[0m".len();
const PLAIN_FORMAT_OVERHEAD: usize = " [".len() + "] ".len() + ".".len() + ": ".len() + "\n".len();
const COLORED_FORMAT_OVERHEAD: usize = ANSI_BOLD_LEN
    + ANSI_RESET_LEN
    + " ".len()
    + "[".len()
    + "] ".len()
    + ".".len()
    + ": ".len()
    + ANSI_RESET_LEN
    + "\n".len();
const REPEATED_USTR_CACHE_CAP: usize = 8;

thread_local! {
    static REPEATED_USTR_CACHE: RefCell<RepeatedUstrCache> =
        const { RefCell::new(RepeatedUstrCache::new()) };
}

/// Storage for structured log fields.
/// Inline capacity is intentionally zero to keep the producer-side `LogLine` payload small.
pub type LogFields = SmallVec<[(Ustr, String); LOG_FIELDS_INLINE_CAP]>;

/// Global log sender which allows multiple log guards per process.
static LOGGER_TX: OnceLock<std::sync::mpsc::Sender<LogEvent>> = OnceLock::new();

/// Global handle to the logging thread - only one thread exists per process.
static LOGGER_HANDLE: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

static LOGGER_WRITER_PID: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoggerLifecycle {
    Uninitialized,
    Running,
    Terminated,
}

/// The logging thread belongs to the process that initialized it.
#[derive(Debug, thiserror::Error)]
#[error("Logging was initialized in another process. Use the 'spawn' multiprocessing start method")]
pub struct InheritedLoggingThread;

/// Process-global logger lifecycle serialization.
static LOGGER_LIFECYCLE: Mutex<LoggerLifecycle> = Mutex::new(LoggerLifecycle::Uninitialized);

#[cfg(all(test, not(all(feature = "simulation", madsim))))]
struct InitPublishHook {
    reached: std::sync::mpsc::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

#[cfg(all(test, not(all(feature = "simulation", madsim))))]
static INIT_PUBLISH_HOOK: Mutex<Option<InitPublishHook>> = Mutex::new(None);

#[cfg(all(test, not(all(feature = "simulation", madsim))))]
enum TestGuardAcquire {
    LifecycleBusy,
    Acquired(Option<LogGuard>),
}

static SHUTDOWN_ON_ERROR: OnceLock<ShutdownOnError> = OnceLock::new();

/// The first error log captured after shutdown-on-error is armed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShutdownOnErrorTrigger {
    /// The UNIX timestamp (ns) of the error log.
    pub timestamp: UnixNanos,
    /// The log component that emitted the error.
    pub component: Ustr,
    /// The formatted error log message.
    pub message: String,
}

#[derive(Debug, Default)]
struct ShutdownOnError {
    armed: AtomicBool,
    triggered: AtomicBool,
    pending: Mutex<Option<ShutdownOnErrorTrigger>>,
}

impl ShutdownOnError {
    fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    fn arm(&self, enabled: bool) {
        self.pending.lock().take();
        self.triggered.store(false, Ordering::Release);
        self.armed.store(enabled, Ordering::Release);
    }

    fn disarm(&self) {
        self.armed.store(false, Ordering::Release);
        self.triggered.store(false, Ordering::Release);

        self.pending.lock().take();
    }

    fn maybe_record_trigger<F>(
        &self,
        level: Level,
        timestamp: UnixNanos,
        component: Ustr,
        message: F,
    ) where
        F: FnOnce() -> String,
    {
        if !self.armed.load(Ordering::Acquire) || level != Level::Error {
            return;
        }

        let mut pending = self.pending.lock();

        if self
            .triggered
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        *pending = Some(ShutdownOnErrorTrigger {
            timestamp,
            component,
            message: message(),
        });
    }

    fn take_trigger(&self) -> Option<ShutdownOnErrorTrigger> {
        if !self.triggered.load(Ordering::Acquire) {
            return None;
        }

        self.pending.lock().take()
    }

    fn try_drain_trigger<F>(&self, drain: F) -> bool
    where
        F: FnOnce(&ShutdownOnErrorTrigger) -> bool,
    {
        if !self.triggered.load(Ordering::Acquire) {
            return false;
        }

        let mut pending = self.pending.lock();

        let Some(trigger) = pending.as_ref() else {
            return false;
        };

        if !drain(trigger) {
            return false;
        }

        pending.take();
        true
    }
}

/// Arms shutdown-on-error handling for the current run.
pub fn arm_shutdown_on_error(enabled: bool) {
    shutdown_on_error().arm(enabled);
}

/// Disarms shutdown-on-error handling and clears any pending trigger.
pub fn disarm_shutdown_on_error() {
    shutdown_on_error().disarm();
}

/// Returns and clears the pending shutdown-on-error trigger, if one was recorded.
pub fn take_shutdown_on_error_trigger() -> Option<ShutdownOnErrorTrigger> {
    shutdown_on_error().take_trigger()
}

/// Conditionally drains the pending shutdown-on-error trigger.
pub fn try_drain_shutdown_on_error_trigger<F>(drain: F) -> bool
where
    F: FnOnce(&ShutdownOnErrorTrigger) -> bool,
{
    shutdown_on_error().try_drain_trigger(drain)
}

fn shutdown_on_error() -> &'static ShutdownOnError {
    SHUTDOWN_ON_ERROR.get_or_init(ShutdownOnError::default)
}

/// Producer-side filtering policy derived from [`LoggerConfig`].
#[derive(Clone, Debug)]
struct FilterPolicy {
    /// Module filters pre-sorted by descending path length for longest-prefix lookup.
    modules_by_longest_prefix: Vec<(Ustr, LevelFilter)>,
    /// Per-component log level overrides.
    components: AHashMap<Ustr, LevelFilter>,
    /// Whether logs without an explicit component/module filter should be skipped.
    components_only: bool,
}

impl FilterPolicy {
    fn from_config(config: &LoggerConfig) -> Option<Self> {
        let modules_by_longest_prefix = sorted_module_filters_from_map(&config.module_level);
        if !config.log_components_only
            && modules_by_longest_prefix.is_empty()
            && config.component_level.is_empty()
        {
            return None;
        }

        Some(Self {
            modules_by_longest_prefix,
            components: config.component_level.clone(),
            components_only: config.log_components_only,
        })
    }

    fn should_skip(&self, component: &Ustr, level: Level) -> bool {
        should_filter_log_inner(
            component,
            level,
            &self.modules_by_longest_prefix,
            &self.components,
            self.components_only,
        )
    }
}

/// A high-performance logger utilizing a MPSC channel under the hood.
///
/// A logger is initialized with a [`LoggerConfig`] to set up different logging levels for
/// stdout, file, and components. The logger spawns a thread that listens for [`LogEvent`]s
/// sent via an MPSC channel.
#[derive(Debug)]
pub struct Logger {
    /// Initialization snapshot for logging levels and behavior.
    ///
    /// Producer filters are derived into `filter_policy` at initialization; mutating this field
    /// after registration does not reload component/module filters.
    pub config: LoggerConfig,
    /// Producer-side component/module filtering policy.
    filter_policy: Option<FilterPolicy>,
    /// Transmitter for sending log events to the 'logging' thread.
    tx: std::sync::mpsc::Sender<LogEvent>,
}

/// Represents a type of log event.
#[derive(Debug)]
pub enum LogEvent {
    /// A log line event.
    Log(LogLine),
    /// A command to flush all logger buffers.
    Flush,
    /// A command to flush and sync file logs to disk, then acknowledge completion.
    Sync(std::sync::mpsc::Sender<anyhow::Result<()>>),
    /// A command to apply a trader ID to subsequent log records.
    SetTraderId(TraderId),
    /// A command to close the logger.
    Close,
}

/// Represents a log event which includes a message.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogLine {
    /// The timestamp for the event.
    pub timestamp: UnixNanos,
    /// The log level for the event.
    pub level: Level,
    /// The color for the log message content.
    pub color: LogColor,
    /// The Nautilus system component the log event originated from.
    pub component: Ustr,
    /// The log message content.
    pub message: String,
    /// Arbitrary structured key-value fields attached to this log event.
    #[serde(default, skip_serializing_if = "SmallVec::is_empty")]
    pub fields: LogFields,
}

impl Display for LogLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}: {}", self.level, self.component, self.message)?;

        for (k, v) in &self.fields {
            write!(f, " {k}={v}")?;
        }

        Ok(())
    }
}

/// A wrapper around a log line that provides formatted and cached representations.
///
/// This struct contains a log line and provides various formatted versions
/// of it, such as plain string, colored string, and JSON. It also caches the
/// results for repeated calls, optimizing performance when the same message
/// needs to be logged multiple times in different formats.
#[derive(Clone, Debug)]
pub struct LogLineWrapper {
    /// The underlying log line that contains the log data.
    line: LogLine,
    /// Cached plain string representation of the log line.
    cache: Option<String>,
    /// Cached colored string representation of the log line.
    colored: Option<String>,
    /// The ID of the trader associated with this log event.
    trader_id: Ustr,
}

impl LogLineWrapper {
    /// Creates a new [`LogLineWrapper`] instance.
    #[must_use]
    pub const fn new(line: LogLine, trader_id: Ustr) -> Self {
        Self {
            line,
            cache: None,
            colored: None,
            trader_id,
        }
    }

    /// Returns the plain log message string, caching the result.
    ///
    /// This method constructs the log line format and caches it for repeated calls. Useful when the
    /// same log message needs to be printed multiple times.
    pub fn get_string(&mut self) -> &str {
        self.cache.get_or_insert_with(|| {
            let timestamp = unix_nanos_to_iso8601(self.line.timestamp);
            let mut s = String::with_capacity(plain_log_line_capacity(
                &timestamp,
                self.trader_id,
                &self.line,
            ));

            write!(
                s,
                "{} [{}] {}.{}: {}",
                timestamp, self.line.level, self.trader_id, self.line.component, self.line.message,
            )
            .expect("writing to String should not fail");

            for (k, v) in &self.line.fields {
                s.push(' ');
                s.push_str(k);
                s.push('=');
                s.push_str(v);
            }

            s.push('\n');
            s
        })
    }

    /// Returns the colored log message string, caching the result.
    ///
    /// This method constructs the colored log line format and caches the result
    /// for repeated calls, providing the message with ANSI color codes if the
    /// logger is configured to use colors.
    pub fn get_colored(&mut self) -> &str {
        self.colored.get_or_insert_with(|| {
            let timestamp = unix_nanos_to_iso8601(self.line.timestamp);
            let color_ansi = self.line.color.as_ansi();
            let mut s = String::with_capacity(colored_log_line_capacity(
                &timestamp,
                color_ansi,
                self.trader_id,
                &self.line,
            ));

            write!(
                s,
                "\x1b[1m{}\x1b[0m {}[{}] {}.{}: {}",
                timestamp,
                color_ansi,
                self.line.level,
                self.trader_id,
                self.line.component,
                self.line.message,
            )
            .expect("writing to String should not fail");

            for (k, v) in &self.line.fields {
                s.push(' ');
                s.push_str(k);
                s.push('=');
                s.push_str(v);
            }

            s.push_str("\x1b[0m\n");
            s
        })
    }

    /// Returns the log message as a JSON string.
    ///
    /// This method serializes the log line and its associated metadata
    /// (timestamp, trader ID, etc.) into a JSON string format. This is useful
    /// for structured logging or when logs need to be stored in a JSON format.
    /// # Panics
    ///
    /// Panics if serialization of the log event to JSON fails.
    #[must_use]
    pub fn get_json(&self) -> String {
        let mut json_string =
            serde_json::to_string(&self).expect("Error serializing log event to string");
        json_string.push('\n');
        json_string
    }
}

fn formatted_fields_len(fields: &LogFields) -> usize {
    fields.iter().map(|(k, v)| 2 + k.len() + v.len()).sum()
}

fn log_line_capacity(
    timestamp: &str,
    trader_id: Ustr,
    line: &LogLine,
    overhead: usize,
    ansi_extra_len: usize,
) -> usize {
    timestamp.len()
        + overhead
        + ansi_extra_len
        + MAX_LEVEL_DISPLAY_LEN
        + trader_id.len()
        + line.component.len()
        + line.message.len()
        + formatted_fields_len(&line.fields)
}

fn plain_log_line_capacity(timestamp: &str, trader_id: Ustr, line: &LogLine) -> usize {
    log_line_capacity(timestamp, trader_id, line, PLAIN_FORMAT_OVERHEAD, 0)
}

fn colored_log_line_capacity(
    timestamp: &str,
    color_ansi: &str,
    trader_id: Ustr,
    line: &LogLine,
) -> usize {
    log_line_capacity(
        timestamp,
        trader_id,
        line,
        COLORED_FORMAT_OVERHEAD,
        color_ansi.len(),
    )
}

impl Serialize for LogLineWrapper {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if has_duplicate_json_field(&self.line.fields) {
            return serialize_log_line_with_indexmap(self, serializer);
        }

        let timestamp = unix_nanos_to_iso8601(self.line.timestamp);
        let mut map = serializer.serialize_map(None)?;

        map.serialize_entry("timestamp", &timestamp)?;
        map.serialize_entry("trader_id", self.trader_id.as_str())?;
        map.serialize_entry("level", &DisplayAsString(&self.line.level))?;
        map.serialize_entry("color", &DisplayAsString(&self.line.color))?;
        map.serialize_entry("component", self.line.component.as_str())?;
        map.serialize_entry("message", &self.line.message)?;

        for (k, v) in &self.line.fields {
            let key = k.as_str();
            if !is_reserved_json_key(key) {
                map.serialize_entry(key, v)?;
            }
        }

        map.end()
    }
}

struct DisplayAsString<'a, T: ?Sized>(&'a T);

impl<T> Serialize for DisplayAsString<'_, T>
where
    T: Display + ?Sized,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self.0)
    }
}

fn is_reserved_json_key(key: &str) -> bool {
    matches!(
        key,
        "timestamp" | "trader_id" | "level" | "color" | "component" | "message"
    )
}

fn has_duplicate_json_field(fields: &LogFields) -> bool {
    if fields.is_empty() {
        return false;
    }

    for (idx, (key, _)) in fields.iter().enumerate() {
        let key = key.as_str();
        if is_reserved_json_key(key) {
            continue;
        }

        if fields
            .iter()
            .take(idx)
            .any(|(prev, _)| !is_reserved_json_key(prev.as_str()) && prev == key)
        {
            return true;
        }
    }

    false
}

fn serialize_log_line_with_indexmap<S>(
    wrapper: &LogLineWrapper,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let mut json_obj = IndexMap::new();
    let timestamp = unix_nanos_to_iso8601(wrapper.line.timestamp);
    json_obj.insert("timestamp".to_string(), timestamp);
    json_obj.insert("trader_id".to_string(), wrapper.trader_id.to_string());
    json_obj.insert("level".to_string(), wrapper.line.level.to_string());
    json_obj.insert("color".to_string(), wrapper.line.color.to_string());
    json_obj.insert("component".to_string(), wrapper.line.component.to_string());
    json_obj.insert("message".to_string(), wrapper.line.message.clone());
    for (k, v) in &wrapper.line.fields {
        let key = k.as_str();
        if !is_reserved_json_key(key) {
            json_obj.insert(k.to_string(), v.clone());
        }
    }

    json_obj.serialize(serializer)
}

fn sorted_module_filters_from_map(
    module_level: &AHashMap<Ustr, LevelFilter>,
) -> Vec<(Ustr, LevelFilter)> {
    let mut filters: Vec<_> = module_level
        .iter()
        .map(|(path, level)| (*path, *level))
        .collect();
    filters.sort_by_key(|(path, _)| std::cmp::Reverse(path.len()));
    filters
}

fn current_log_timestamp() -> UnixNanos {
    if LOGGING_REALTIME.load(Ordering::Relaxed) {
        get_atomic_clock_realtime().get_time_ns()
    } else {
        get_atomic_clock_static().get_time_ns()
    }
}

fn intern_repeated(value: &str) -> Ustr {
    REPEATED_USTR_CACHE.with(|cache| {
        let mut cache_state = cache.borrow_mut();
        let ptr = value.as_ptr() as usize;
        let len = value.len();

        // Targets and components are usually repeated static strings; the content check keeps
        // dynamic RecordBuilder targets correct if an allocator reuses the same pointer.
        for entry in cache_state.entries.iter().flatten() {
            if entry.ptr == ptr && entry.len == len && entry.value == value {
                return entry.value;
            }
        }

        let interned = Ustr::from(value);
        let insert_idx = cache_state.next;
        cache_state.entries[insert_idx] = Some(RepeatedUstrCacheEntry {
            ptr,
            len,
            value: interned,
        });

        cache_state.next = (insert_idx + 1) % REPEATED_USTR_CACHE_CAP;
        interned
    })
}

#[derive(Clone, Copy)]
struct RepeatedUstrCacheEntry {
    ptr: usize,
    len: usize,
    value: Ustr,
}

#[derive(Clone, Copy)]
struct RepeatedUstrCache {
    entries: [Option<RepeatedUstrCacheEntry>; REPEATED_USTR_CACHE_CAP],
    next: usize,
}

impl RepeatedUstrCache {
    const fn new() -> Self {
        Self {
            entries: [None; REPEATED_USTR_CACHE_CAP],
            next: 0,
        }
    }
}

fn intern_component_value(value: &log::kv::Value<'_>) -> Ustr {
    match value.to_borrowed_str() {
        Some(component) => intern_repeated(component),
        None => Ustr::from(&value.to_string()),
    }
}

#[derive(Default)]
struct ComponentProbe {
    component: Option<Ustr>,
}

impl<'kvs> log::kv::VisitSource<'kvs> for ComponentProbe {
    fn visit_pair(
        &mut self,
        key: log::kv::Key<'kvs>,
        value: log::kv::Value<'kvs>,
    ) -> Result<(), log::kv::Error> {
        if key.as_str() == KV_COMPONENT {
            self.component = Some(intern_component_value(&value));
        }

        Ok(())
    }
}

#[derive(Default)]
struct PayloadCollector {
    color: Option<LogColor>,
    fields: LogFields,
}

impl<'kvs> log::kv::VisitSource<'kvs> for PayloadCollector {
    fn visit_pair(
        &mut self,
        key: log::kv::Key<'kvs>,
        value: log::kv::Value<'kvs>,
    ) -> Result<(), log::kv::Error> {
        match key.as_str() {
            KV_COLOR => {
                self.color = value.to_u64().map(|v| (v as u8).into());
            }
            KV_COMPONENT => {}
            _ => {
                self.fields
                    .push((Ustr::from(key.as_str()), value.to_string()));
            }
        }

        Ok(())
    }
}

#[derive(Default)]
struct FieldCollector {
    color: Option<LogColor>,
    component: Option<Ustr>,
    fields: LogFields,
}

impl<'kvs> log::kv::VisitSource<'kvs> for FieldCollector {
    fn visit_pair(
        &mut self,
        key: log::kv::Key<'kvs>,
        value: log::kv::Value<'kvs>,
    ) -> Result<(), log::kv::Error> {
        match key.as_str() {
            KV_COLOR => {
                self.color = value.to_u64().map(|v| (v as u8).into());
            }
            KV_COMPONENT => {
                self.component = Some(intern_component_value(&value));
            }
            _ => {
                self.fields
                    .push((Ustr::from(key.as_str()), value.to_string()));
            }
        }

        Ok(())
    }
}

impl Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        if LOGGING_BYPASSED.load(Ordering::Relaxed) {
            return metadata.level() == Level::Error && shutdown_on_error().is_armed();
        }

        metadata.level() == Level::Error
            || metadata.level() <= self.config.stdout_level
            || metadata.level() <= self.config.fileout_level
    }

    fn log(&self, record: &log::Record) {
        let level = record.level();
        if LOGGING_BYPASSED.load(Ordering::Relaxed) {
            if level == Level::Error {
                record_shutdown_on_error(record);
            }

            return;
        }

        if self.enabled(record.metadata()) {
            if let Some(filter_policy) = &self.filter_policy {
                // Probe only the component before filtering. Filtered error logs still need
                // enough payload to trigger shutdown-on-error.
                let mut probe = ComponentProbe::default();
                let _ = record.key_values().visit(&mut probe);
                let component = probe
                    .component
                    .unwrap_or_else(|| intern_repeated(record.metadata().target()));

                if filter_policy.should_skip(&component, level) {
                    if level == Level::Error {
                        shutdown_on_error().maybe_record_trigger(
                            level,
                            current_log_timestamp(),
                            component,
                            || format!("{}", record.args()),
                        );
                    }

                    return;
                }

                let timestamp = current_log_timestamp();
                let mut collector = PayloadCollector::default();
                let _ = record.key_values().visit(&mut collector);
                let color = collector.color.unwrap_or_else(|| level.into());

                let line = LogLine {
                    timestamp,
                    level,
                    color,
                    component,
                    message: format!("{}", record.args()),
                    fields: collector.fields,
                };

                shutdown_on_error().maybe_record_trigger(
                    line.level,
                    line.timestamp,
                    line.component,
                    || line.message.clone(),
                );
                self.send_log_line(line);
                return;
            }

            // With no component/module filters configured, keep the producer path to one KV visit.
            let timestamp = current_log_timestamp();
            let mut collector = FieldCollector::default();
            let _ = record.key_values().visit(&mut collector);
            let color = collector.color.unwrap_or_else(|| level.into());
            let component = collector
                .component
                .unwrap_or_else(|| intern_repeated(record.metadata().target()));

            let line = LogLine {
                timestamp,
                level,
                color,
                component,
                message: format!("{}", record.args()),
                fields: collector.fields,
            };

            shutdown_on_error().maybe_record_trigger(
                line.level,
                line.timestamp,
                line.component,
                || line.message.clone(),
            );
            self.send_log_line(line);
        }
    }

    fn flush(&self) {
        // Don't attempt to flush if we're already bypassed/shutdown
        if LOGGING_BYPASSED.load(Ordering::Relaxed) {
            return;
        }

        if let Err(e) = self.tx.send(LogEvent::Flush) {
            let _ = writeln!(io::stderr(), "Error sending flush log event: {e}");
        }
    }
}

fn record_shutdown_on_error(record: &log::Record) {
    let mut probe = ComponentProbe::default();
    let _ = record.key_values().visit(&mut probe);
    let component = probe
        .component
        .unwrap_or_else(|| intern_repeated(record.metadata().target()));

    shutdown_on_error().maybe_record_trigger(
        record.level(),
        current_log_timestamp(),
        component,
        || format!("{}", record.args()),
    );
}

impl Logger {
    /// Creates a logger instance for direct benchmark harnesses.
    ///
    /// This bypasses the global `log::set_logger` singleton so benchmark code can compare
    /// multiple logger configurations in one process. It does not spawn a writer thread.
    #[doc(hidden)]
    #[must_use]
    pub fn new_for_benchmark(config: LoggerConfig, tx: std::sync::mpsc::Sender<LogEvent>) -> Self {
        let filter_policy = FilterPolicy::from_config(&config);

        Self {
            config,
            filter_policy,
            tx,
        }
    }

    fn send_log_line(&self, line: LogLine) {
        if let Err(SendError(LogEvent::Log(line))) = self.tx.send(LogEvent::Log(line)) {
            let _ = writeln!(
                io::stderr(),
                "Error sending log event (receiver closed): {line}"
            );
        }
    }

    /// Initializes the logger based on the `NAUTILUS_LOG` environment variable.
    ///
    /// # Errors
    ///
    /// Returns an error if reading the environment variable or parsing the configuration fails.
    pub fn init_with_env(
        trader_id: TraderId,
        instance_id: UUID4,
        file_config: FileWriterConfig,
    ) -> anyhow::Result<LogGuard> {
        let config = LoggerConfig::from_env()?;
        Self::init_with_config(trader_id, instance_id, config, file_config)
    }

    /// Initializes the logger with the given configuration.
    ///
    /// Calls made while the logger is running retain its configuration and any open file.
    /// Default file names continue to use the original trader ID.
    ///
    /// When a native writer is running and all prior guards have dropped, initialization queues
    /// the new trader ID behind existing records. Overlapping guards keep the current trader ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the logger cannot open the log file, start its thread, register,
    /// or queue a trader ID change.
    /// Returns an error after shutdown, when the logging thread belongs to another process,
    /// or when the guard limit is reached.
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        expect(clippy::needless_pass_by_value)
    )]
    pub fn init_with_config(
        trader_id: TraderId,
        instance_id: UUID4,
        config: LoggerConfig,
        file_config: FileWriterConfig,
    ) -> anyhow::Result<LogGuard> {
        anyhow::ensure!(!writer_is_inherited(), InheritedLoggingThread);

        let mut lifecycle = LOGGER_LIFECYCLE.lock();
        match *lifecycle {
            LoggerLifecycle::Running => return Self::reacquire_guard_locked(trader_id),
            LoggerLifecycle::Terminated => {
                anyhow::bail!("Logging has been shut down and cannot be re-initialized");
            }
            LoggerLifecycle::Uninitialized => {}
        }

        // Open the log file before spawning the thread so an unusable path fails init
        #[cfg(not(all(feature = "simulation", madsim)))]
        let file_writer_opt = if config.bypass_logging || config.fileout_level == LevelFilter::Off {
            None
        } else {
            Some(FileWriter::new(
                trader_id.to_string(),
                instance_id.to_string(),
                file_config.clone(),
                config.fileout_level,
                config.clear_log_file,
                config.fileout_sync_on_flush,
            )?)
        };

        let (tx, rx) = std::sync::mpsc::channel::<LogEvent>();
        let filter_policy = FilterPolicy::from_config(&config);

        #[cfg(not(all(feature = "simulation", madsim)))]
        let handle = if config.bypass_logging {
            None
        } else {
            LOGGER_WRITER_PID.store(std::process::id(), Ordering::Release);

            let handle = std::thread::Builder::new()
                .name(LOGGING.to_string())
                .spawn({
                    let config = config.clone();
                    move || {
                        Self::handle_messages(trader_id, config, file_writer_opt, rx);
                    }
                })
                .inspect_err(|_| LOGGER_WRITER_PID.store(0, Ordering::Release))?;

            Some(handle)
        };

        let logger = Self {
            config: config.clone(),
            filter_policy,
            tx: tx.clone(),
        };

        if let Err(e) = set_boxed_logger(Box::new(logger)) {
            #[cfg(not(all(feature = "simulation", madsim)))]
            close_writer(Some(&tx), handle);
            *lifecycle = LoggerLifecycle::Terminated;
            return Err(e.into());
        }

        #[cfg(all(test, not(all(feature = "simulation", madsim))))]
        if let Some(hook) = INIT_PUBLISH_HOOK.lock().take() {
            let _ = hook.reached.send(());
            let _ = hook.resume.recv();
        }

        // Store the sender globally so additional guards can be created
        if let Err(tx) = LOGGER_TX.set(tx) {
            #[cfg(not(all(feature = "simulation", madsim)))]
            close_writer(Some(&tx), handle);
            drop(tx);
            *lifecycle = LoggerLifecycle::Terminated;
            anyhow::bail!("Global logging sender was already published");
        }

        if config.bypass_logging {
            super::logging_set_bypass();
        }

        let is_colored = config.is_colored;

        let print_config = config.print_config;
        if print_config {
            println!("STATIC_MAX_LEVEL={STATIC_MAX_LEVEL}");
            println!("Logger initialized with {config:?} {file_config:?}");
        }

        #[cfg(not(all(feature = "simulation", madsim)))]
        {
            // Store the handle globally
            let mut handle_guard = LOGGER_HANDLE.lock();
            debug_assert!(
                handle_guard.is_none(),
                "LOGGER_HANDLE already set - re-initialization not supported"
            );
            *handle_guard = handle;
        }

        #[cfg(all(feature = "simulation", madsim))]
        {
            // Under simulation, the background writer thread would escape the
            // madsim scheduler. Drop the receiver so the channel closes cleanly
            // and force the bypass flag so subsequent log calls no-op without
            // SendError noise.
            let _ = (trader_id, instance_id, config, file_config, rx);
            super::logging_set_bypass();
        }

        let max_level = log::LevelFilter::Trace;
        set_max_level(max_level);

        if print_config {
            println!("Logger set as `log` implementation with max level {max_level}");
        }

        super::LOGGING_INITIALIZED.store(true, Ordering::SeqCst);
        super::LOGGING_COLORED.store(is_colored, Ordering::SeqCst);
        *lifecycle = LoggerLifecycle::Running;

        LogGuard::new_locked()
            .ok_or_else(|| anyhow::anyhow!("Failed to create LogGuard from global sender"))
    }

    fn reacquire_guard_locked(trader_id: TraderId) -> anyhow::Result<LogGuard> {
        #[cfg(not(all(feature = "simulation", madsim)))]
        if LOGGING_GUARDS_ACTIVE.load(Ordering::Relaxed) == 0
            && LOGGER_WRITER_PID.load(Ordering::Relaxed) != 0
            && let Some(tx) = LOGGER_TX.get()
        {
            tx.send(LogEvent::SetTraderId(trader_id))
                .map_err(|e| anyhow::anyhow!("failed to set logging trader ID: {e}"))?;
        }

        #[cfg(all(feature = "simulation", madsim))]
        let _ = trader_id;

        LogGuard::new_locked().ok_or_else(|| {
            anyhow::anyhow!("Logging already initialized but new guard could not be created")
        })
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[expect(clippy::needless_pass_by_value)]
    fn handle_messages(
        trader_id: TraderId,
        config: LoggerConfig,
        mut file_writer_opt: Option<FileWriter>,
        rx: std::sync::mpsc::Receiver<LogEvent>,
    ) {
        let LoggerConfig {
            stdout_level,
            fileout_level: _,
            component_level: _,
            module_level: _,
            log_components_only: _,
            is_colored,
            print_config: _,
            use_tracing: _,
            bypass_logging: _,
            file_config: _,
            clear_log_file: _,
            fileout_sync_on_flush: _,
            buffered_stdout,
        } = config;

        let mut trader_id = trader_id.inner();

        // Set up std I/O buffers
        let mut stdout_writer = StdoutWriter::new(stdout_level, is_colored, buffered_stdout);
        let mut stderr_writer = StderrWriter::new(is_colored);

        let mut process = |event: LogEvent,
                           stdout_writer: &mut StdoutWriter,
                           stderr_writer: &mut StderrWriter,
                           file_writer_opt: &mut Option<FileWriter>| {
            match event {
                LogEvent::Log(line) => {
                    let mut wrapper = LogLineWrapper::new(line, trader_id);
                    if stderr_writer.enabled(&wrapper.line) {
                        if is_colored {
                            stderr_writer.write(wrapper.get_colored());
                        } else {
                            stderr_writer.write(wrapper.get_string());
                        }
                    }

                    if stdout_writer.enabled(&wrapper.line) {
                        if is_colored {
                            stdout_writer.write(wrapper.get_colored());
                        } else {
                            stdout_writer.write(wrapper.get_string());
                        }
                    }

                    if let Some(file_writer) = file_writer_opt
                        && file_writer.enabled(&wrapper.line)
                    {
                        if file_writer.json_format {
                            file_writer.write(&wrapper.get_json());
                        } else {
                            file_writer.write(wrapper.get_string());
                        }
                    }
                }
                LogEvent::Flush => {
                    stdout_writer.flush();
                    stderr_writer.flush();

                    if let Some(file_writer) = file_writer_opt {
                        file_writer.flush();
                    }
                }
                LogEvent::Sync(done) => {
                    stdout_writer.flush();
                    stderr_writer.flush();

                    let result = if let Some(file_writer) = file_writer_opt {
                        file_writer.flush_and_sync().map_err(anyhow::Error::from)
                    } else {
                        Ok(())
                    };

                    let _ = done.send(result);
                }
                LogEvent::SetTraderId(next) => trader_id = next.inner(),
                LogEvent::Close => {
                    // Close handled in the main loop; ignore here.
                }
            }
        };

        let mut file_flush_due = Instant::now() + FILE_FLUSH_INTERVAL; // dst-ok
        let mut queued_since_check = 0;

        // Continue to receive and handle log events until channel is hung up
        loop {
            let event = match Self::recv_event(
                &rx,
                &mut file_writer_opt,
                &mut file_flush_due,
                &mut queued_since_check,
            ) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };

            match event {
                LogEvent::Log(_)
                | LogEvent::Flush
                | LogEvent::Sync(_)
                | LogEvent::SetTraderId(_) => process(
                    event,
                    &mut stdout_writer,
                    &mut stderr_writer,
                    &mut file_writer_opt,
                ),
                LogEvent::Close => {
                    // First flush what's been written so far
                    stdout_writer.flush();
                    stderr_writer.flush();

                    if let Some(ref mut file_writer) = file_writer_opt {
                        file_writer.flush();
                    }

                    // Drain any remaining events that may have raced with shutdown
                    // This ensures logs enqueued just before/around shutdown aren't lost.
                    while let Ok(evt) = rx.try_recv() {
                        match evt {
                            LogEvent::Close => (), // ignore extra Close events
                            _ => process(
                                evt,
                                &mut stdout_writer,
                                &mut stderr_writer,
                                &mut file_writer_opt,
                            ),
                        }
                    }

                    // Final flush after draining
                    stdout_writer.flush();
                    stderr_writer.flush();

                    if let Some(ref mut file_writer) = file_writer_opt {
                        file_writer.flush_and_sync_logged();
                    }

                    break;
                }
            }
        }
    }

    // Checks the flush deadline once per batch of queued events or when the queue is empty, so
    // console-only traffic cannot starve the file flush and a busy thread avoids per-event clock reads
    #[cfg(not(all(feature = "simulation", madsim)))]
    fn recv_event(
        rx: &std::sync::mpsc::Receiver<LogEvent>,
        file_writer_opt: &mut Option<FileWriter>,
        file_flush_due: &mut Instant,
        queued_since_check: &mut u32,
    ) -> Result<LogEvent, RecvTimeoutError> {
        let queued = match rx.try_recv() {
            Ok(event) => Some(event),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => return Err(RecvTimeoutError::Disconnected),
        };

        let Some(file_writer) = file_writer_opt else {
            return match queued {
                Some(event) => Ok(event),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
        };

        let queued = match queued {
            Some(event) if *queued_since_check + 1 < FILE_FLUSH_CHECK_EVENTS => {
                *queued_since_check += 1;
                return Ok(event);
            }
            queued => queued,
        };

        *queued_since_check = 0;
        let now = Instant::now(); // dst-ok
        if now >= *file_flush_due {
            if let Err(e) = file_writer.flush_buffer() {
                let _ = writeln!(io::stderr(), "Error flushing log file: {e:?}");
            }

            *file_flush_due = now + FILE_FLUSH_INTERVAL;
        }

        match queued {
            Some(event) => Ok(event),
            None => rx.recv_timeout(file_flush_due.saturating_duration_since(now)),
        }
    }
}

/// Determines if a log line should be filtered out based on module and component filters.
///
/// Returns `true` if the line should be skipped (filtered out), `false` if it should be logged.
///
/// The `module_filters_sorted` slice must be pre-sorted by descending path length so the
/// first `starts_with` match is the longest prefix.
#[must_use]
pub fn should_filter_log(
    component: &Ustr,
    line_level: log::Level,
    module_filters_sorted: &[(Ustr, LevelFilter)],
    component_level: &AHashMap<Ustr, LevelFilter>,
    log_components_only: bool,
) -> bool {
    should_filter_log_inner(
        component,
        line_level,
        module_filters_sorted,
        component_level,
        log_components_only,
    )
}

fn should_filter_log_inner(
    component: &Ustr,
    line_level: log::Level,
    module_filters_sorted: &[(Ustr, LevelFilter)],
    component_level: &AHashMap<Ustr, LevelFilter>,
    log_components_only: bool,
) -> bool {
    if module_filters_sorted.is_empty() && component_level.is_empty() {
        return log_components_only;
    }

    // Module filter: first match in sorted list is longest prefix
    let module_filter = module_filters_sorted
        .iter()
        .find(|(path, _)| component.starts_with(path.as_str()))
        .map(|(_, level)| *level);

    let component_filter = component_level.get(component).copied();
    if log_components_only && module_filter.is_none() && component_filter.is_none() {
        return true;
    }

    // Module filter takes precedence over component filter
    module_filter
        .or(component_filter)
        .is_some_and(|filter_level| line_level > filter_level)
}

/// Gracefully shuts down the logging subsystem.
///
/// This is the sole terminal lifecycle operation. It prevents further logging, closes and joins
/// the writer thread, and prevents subsequent logger initialization.
///
/// # Safety
///
/// Safe to call multiple times. Thread join is skipped if called from the logging thread.
pub(crate) fn shutdown_graceful() {
    if writer_is_inherited() {
        return;
    }

    let mut lifecycle = LOGGER_LIFECYCLE.lock();
    if *lifecycle == LoggerLifecycle::Terminated {
        return;
    }

    // Prevent further logging
    LOGGING_BYPASSED.store(true, Ordering::SeqCst);
    log::set_max_level(log::LevelFilter::Off);

    let handle = LOGGER_HANDLE.lock().take();
    close_writer(LOGGER_TX.get(), handle);

    LOGGING_INITIALIZED.store(false, Ordering::SeqCst);
    *lifecycle = LoggerLifecycle::Terminated;
}

pub(super) fn clear_bypass() -> bool {
    if LOGGER_WRITER_PID.load(Ordering::Acquire) != std::process::id() {
        return false;
    }

    let lifecycle = LOGGER_LIFECYCLE.lock();
    if *lifecycle != LoggerLifecycle::Running || LOGGER_WRITER_PID.load(Ordering::Relaxed) == 0 {
        return false;
    }

    LOGGING_BYPASSED.store(false, Ordering::Relaxed);
    true
}

/// Returns whether the process-global logger is running.
pub(crate) fn is_running() -> bool {
    *LOGGER_LIFECYCLE.lock() == LoggerLifecycle::Running
}

/// Flushes and syncs file logs to disk through the logging thread.
///
/// This is a no-op before initialization, after shutdown, or when logging starts without a thread.
///
/// # Errors
///
/// Returns an error if the logging thread belongs to another process or the sync request cannot be
/// delivered or acknowledged.
pub fn sync_to_disk() -> anyhow::Result<()> {
    #[cfg(all(feature = "simulation", madsim))]
    {
        Ok(())
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    {
        anyhow::ensure!(!writer_is_inherited(), InheritedLoggingThread);

        let lifecycle = LOGGER_LIFECYCLE.lock();
        if *lifecycle != LoggerLifecycle::Running || LOGGER_WRITER_PID.load(Ordering::Relaxed) == 0
        {
            return Ok(());
        }

        let Some(tx) = LOGGER_TX.get() else {
            anyhow::bail!("Logging is running without a published sender");
        };

        sync_sender_to_disk(tx)
    }
}

#[cfg(not(all(feature = "simulation", madsim)))]
fn sync_sender_to_disk(tx: &std::sync::mpsc::Sender<LogEvent>) -> anyhow::Result<()> {
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    tx.send(LogEvent::Sync(done_tx))
        .map_err(|e| anyhow::anyhow!("failed to request logging sync: {e}"))?;

    done_rx
        .recv()
        .map_err(|e| anyhow::anyhow!("failed to receive logging sync acknowledgement: {e}"))?
}

/// Logs a message with the given level, color, and component.
pub fn log<T: AsRef<str>>(level: LogLevel, color: LogColor, component: Ustr, message: T) {
    let color = Value::from(color as u8);

    match level {
        LogLevel::Off => {}
        LogLevel::Trace => {
            log::trace!(component = component.to_value(), color = color; "{}", message.as_ref());
        }
        LogLevel::Debug => {
            log::debug!(component = component.to_value(), color = color; "{}", message.as_ref());
        }
        LogLevel::Info => {
            log::info!(component = component.to_value(), color = color; "{}", message.as_ref());
        }
        LogLevel::Warning => {
            log::warn!(component = component.to_value(), color = color; "{}", message.as_ref());
        }
        LogLevel::Error => {
            log::error!(component = component.to_value(), color = color; "{}", message.as_ref());
        }
    }
}

/// A guard that manages the lifecycle of the logging subsystem.
///
/// `LogGuard` tracks active users of the process-global logging subsystem. Dropping the last guard
/// synchronously flushes and syncs pending file logs, but leaves the logging thread running so a
/// later initialization can acquire a valid guard. Only [`crate::logging::logging_shutdown`]
/// permanently terminates the logging thread.
///
/// # Reference Counting
///
/// The logging system maintains a global atomic counter of active `LogGuard` instances. This
/// ensures that:
/// - The logging thread remains active for the process lifetime, including while no guards exist.
/// - Pending log messages are flushed when intermediate guards are dropped.
/// - Pending file logs are synchronously flushed and synced when the last guard is dropped.
///
/// # Shutdown Behavior
///
/// Call [`crate::logging::logging_shutdown`] for terminal shutdown. After shutdown, no new guards
/// can be acquired and the logger cannot be re-initialized.
///
/// **Python on Windows:** Non-deterministic GC order during interpreter shutdown can
/// occasionally prevent proper thread join, resulting in truncated logs.
///
/// # Limits
///
/// The system supports a maximum of 255 concurrent `LogGuard` instances.
#[cfg_attr(feature = "python", pyo3::pyclass(module = "nautilus_trader.common"))]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.common")
)]
#[derive(Debug)]
pub struct LogGuard {
    #[cfg(not(all(feature = "simulation", madsim)))]
    tx: std::sync::mpsc::Sender<LogEvent>,
}

impl LogGuard {
    /// Creates a new [`LogGuard`] instance from the global logger.
    ///
    /// Returns `None` if the logger is unavailable in this process or the active `LogGuard`
    /// count would exceed 255.
    #[must_use]
    pub fn new() -> Option<Self> {
        if writer_is_inherited() {
            return None;
        }

        let lifecycle = LOGGER_LIFECYCLE.lock();

        Self::new_from_lifecycle(&lifecycle)
    }

    fn new_from_lifecycle(lifecycle: &LoggerLifecycle) -> Option<Self> {
        if *lifecycle != LoggerLifecycle::Running {
            return None;
        }

        Self::new_locked()
    }

    #[cfg(all(test, not(all(feature = "simulation", madsim))))]
    fn try_new_for_test() -> TestGuardAcquire {
        match LOGGER_LIFECYCLE.try_lock() {
            Some(lifecycle) => TestGuardAcquire::Acquired(Self::new_from_lifecycle(&lifecycle)),
            None => TestGuardAcquire::LifecycleBusy,
        }
    }

    fn new_locked() -> Option<Self> {
        #[cfg(not(all(feature = "simulation", madsim)))]
        let tx = LOGGER_TX.get()?;
        #[cfg(all(feature = "simulation", madsim))]
        LOGGER_TX.get()?;
        LOGGING_GUARDS_ACTIVE
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                if count == u8::MAX {
                    None
                } else {
                    Some(count + 1)
                }
            })
            .ok()?;

        Some(Self {
            #[cfg(not(all(feature = "simulation", madsim)))]
            tx: tx.clone(),
        })
    }
}

impl Drop for LogGuard {
    /// Handles cleanup when a `LogGuard` is dropped.
    ///
    /// Sends `Flush` if other guards remain active. The last guard synchronously flushes and syncs
    /// file output while leaving the process-global logging thread running.
    fn drop(&mut self) {
        if writer_is_inherited() {
            return;
        }

        let lifecycle = LOGGER_LIFECYCLE.lock();

        let previous_count = LOGGING_GUARDS_ACTIVE
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                assert!(count != 0, "LogGuard reference count underflow");
                Some(count - 1)
            })
            .expect("Failed to decrement LogGuard count");

        if *lifecycle != LoggerLifecycle::Running || LOGGER_WRITER_PID.load(Ordering::Relaxed) == 0
        {
            return;
        }

        #[cfg(all(feature = "simulation", madsim))]
        let _ = previous_count;

        #[cfg(not(all(feature = "simulation", madsim)))]
        if previous_count == 1 {
            if let Err(e) = sync_sender_to_disk(&self.tx) {
                let _ = writeln!(
                    io::stderr(),
                    "Error syncing logs after dropping the last LogGuard: {e}"
                );
            }
        } else {
            // Other LogGuards are still active, just flush our logs
            let _ = self.tx.send(LogEvent::Flush);
        }
    }
}

pub(super) fn writer_is_inherited() -> bool {
    let pid = LOGGER_WRITER_PID.load(Ordering::Acquire);
    pid != 0 && pid != std::process::id()
}

fn close_writer(
    tx: Option<&std::sync::mpsc::Sender<LogEvent>>,
    handle: Option<std::thread::JoinHandle<()>>,
) {
    let Some(handle) = handle else {
        return;
    };

    if let Some(tx) = tx {
        let _ = tx.send(LogEvent::Close);
    }

    if handle.thread().id() != std::thread::current().id() {
        let _ = handle.join();
    }

    LOGGER_WRITER_PID.store(0, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use ahash::AHashMap;
    use log::LevelFilter;
    use nautilus_core::UUID4;
    use nautilus_model::identifiers::TraderId;
    use rstest::*;
    use serde_json::Value;
    use tempfile::tempdir;
    use ustr::Ustr;

    use super::*;
    use crate::enums::LogColor;

    #[rstest]
    fn log_message_serialization() {
        let log_message = LogLine {
            timestamp: UnixNanos::default(),
            level: log::Level::Info,
            color: LogColor::Normal,
            component: Ustr::from("Portfolio"),
            message: "This is a log message".to_string(),
            fields: SmallVec::new(),
        };

        let serialized_json = serde_json::to_string(&log_message).unwrap();
        let deserialized_value: Value = serde_json::from_str(&serialized_json).unwrap();

        assert_eq!(deserialized_value["level"], "INFO");
        assert_eq!(deserialized_value["component"], "Portfolio");
        assert_eq!(deserialized_value["message"], "This is a log message");
    }

    #[rstest]
    fn log_config_parsing() {
        let config =
            LoggerConfig::from_spec("stdout=Info;is_colored;fileout=Debug;RiskEngine=Error")
                .unwrap();
        assert_eq!(
            config,
            LoggerConfig {
                stdout_level: LevelFilter::Info,
                fileout_level: LevelFilter::Debug,
                component_level: AHashMap::from_iter(vec![(
                    Ustr::from("RiskEngine"),
                    LevelFilter::Error
                )]),
                module_level: AHashMap::new(),
                log_components_only: false,
                is_colored: true,
                print_config: false,
                use_tracing: false,
                ..Default::default()
            }
        );
    }

    #[rstest]
    fn log_config_parsing2() {
        let config = LoggerConfig::from_spec("stdout=Warn;print_config;fileout=Error;").unwrap();
        assert_eq!(
            config,
            LoggerConfig {
                stdout_level: LevelFilter::Warn,
                fileout_level: LevelFilter::Error,
                component_level: AHashMap::new(),
                module_level: AHashMap::new(),
                log_components_only: false,
                is_colored: true,
                print_config: true,
                use_tracing: false,
                ..Default::default()
            }
        );
    }

    #[rstest]
    fn log_config_parsing_with_log_components_only() {
        let config =
            LoggerConfig::from_spec("stdout=Info;log_components_only;RiskEngine=Debug").unwrap();
        assert_eq!(
            config,
            LoggerConfig {
                stdout_level: LevelFilter::Info,
                fileout_level: LevelFilter::Off,
                component_level: AHashMap::from_iter(vec![(
                    Ustr::from("RiskEngine"),
                    LevelFilter::Debug
                )]),
                module_level: AHashMap::new(),
                log_components_only: true,
                is_colored: true,
                print_config: false,
                use_tracing: false,
                ..Default::default()
            }
        );
    }

    #[rstest]
    fn test_log_line_wrapper_plain_string() {
        let line = LogLine {
            timestamp: 1_650_000_000_000_000_000.into(),
            level: log::Level::Info,
            color: LogColor::Normal,
            component: Ustr::from("TestComponent"),
            message: "Test message".to_string(),
            fields: SmallVec::new(),
        };

        let mut wrapper = LogLineWrapper::new(line, Ustr::from("TRADER-001"));
        let result = wrapper.get_string();

        assert!(result.contains("TRADER-001"));
        assert!(result.contains("TestComponent"));
        assert!(result.contains("Test message"));
        assert!(result.contains("[INFO]"));
        assert!(result.ends_with('\n'));
        // Should NOT contain ANSI codes
        assert!(!result.contains("\x1b["));
    }

    #[rstest]
    fn test_log_line_wrapper_colored_string() {
        let line = LogLine {
            timestamp: 1_650_000_000_000_000_000.into(),
            level: log::Level::Info,
            color: LogColor::Green,
            component: Ustr::from("TestComponent"),
            message: "Test message".to_string(),
            fields: SmallVec::new(),
        };

        let mut wrapper = LogLineWrapper::new(line, Ustr::from("TRADER-001"));
        let result = wrapper.get_colored();

        assert!(result.contains("TRADER-001"));
        assert!(result.contains("TestComponent"));
        assert!(result.contains("Test message"));
        // Should contain ANSI codes
        assert!(result.contains("\x1b["));
        assert!(result.ends_with('\n'));
    }

    #[rstest]
    fn test_log_line_wrapper_json_output() {
        let line = LogLine {
            timestamp: 1_650_000_000_000_000_000.into(),
            level: log::Level::Warn,
            color: LogColor::Yellow,
            component: Ustr::from("RiskEngine"),
            message: "Warning message".to_string(),
            fields: SmallVec::new(),
        };

        let wrapper = LogLineWrapper::new(line, Ustr::from("TRADER-002"));
        let json = wrapper.get_json();

        let parsed: Value = serde_json::from_str(json.trim()).unwrap();
        assert_eq!(parsed["trader_id"], "TRADER-002");
        assert_eq!(parsed["component"], "RiskEngine");
        assert_eq!(parsed["message"], "Warning message");
        assert_eq!(parsed["level"], "WARN");
        assert_eq!(parsed["color"], "YELLOW");
    }

    #[rstest]
    fn test_log_line_wrapper_caches_string() {
        let line = LogLine {
            timestamp: 1_650_000_000_000_000_000.into(),
            level: log::Level::Info,
            color: LogColor::Normal,
            component: Ustr::from("Test"),
            message: "Cached".to_string(),
            fields: SmallVec::new(),
        };

        let mut wrapper = LogLineWrapper::new(line, Ustr::from("TRADER"));
        let first = wrapper.get_string().to_string();
        let second = wrapper.get_string().to_string();

        assert_eq!(first, second);
    }

    #[rstest]
    fn test_log_line_display() {
        let line = LogLine {
            timestamp: 0.into(),
            level: log::Level::Error,
            color: LogColor::Red,
            component: Ustr::from("Component"),
            message: "Error occurred".to_string(),
            fields: SmallVec::new(),
        };

        let display = format!("{line}");
        assert_eq!(display, "[ERROR] Component: Error occurred");
    }

    #[rstest]
    fn test_log_line_display_with_fields() {
        let line = LogLine {
            timestamp: 0.into(),
            level: log::Level::Info,
            color: LogColor::Normal,
            component: Ustr::from("RiskEngine"),
            message: "Order filled".to_string(),
            fields: smallvec::smallvec![
                (Ustr::from("venue"), "BINANCE".to_string()),
                (Ustr::from("order_id"), "O-001".to_string()),
            ],
        };

        let display = format!("{line}");
        assert_eq!(
            display,
            "[INFO] RiskEngine: Order filled venue=BINANCE order_id=O-001"
        );
    }

    #[rstest]
    fn test_log_line_wrapper_plain_string_with_fields() {
        let line = LogLine {
            timestamp: 1_650_000_000_000_000_000.into(),
            level: log::Level::Info,
            color: LogColor::Normal,
            component: Ustr::from("DataEngine"),
            message: "Connected".to_string(),
            fields: smallvec::smallvec![
                (Ustr::from("venue"), "BINANCE".to_string()),
                (Ustr::from("product_type"), "SPOT".to_string()),
            ],
        };

        let mut wrapper = LogLineWrapper::new(line, Ustr::from("TRADER-001"));
        let result = wrapper.get_string();

        assert!(result.contains("Connected"));
        assert!(result.contains("venue=BINANCE"));
        assert!(result.contains("product_type=SPOT"));
        assert!(result.ends_with('\n'));
        assert!(!result.contains("\x1b["));
    }

    #[rstest]
    fn test_log_line_wrapper_json_with_fields() {
        let line = LogLine {
            timestamp: 1_650_000_000_000_000_000.into(),
            level: log::Level::Info,
            color: LogColor::Normal,
            component: Ustr::from("RiskEngine"),
            message: "Order filled".to_string(),
            fields: smallvec::smallvec![
                (Ustr::from("strategy_id"), "S-001".to_string()),
                (Ustr::from("venue"), "BINANCE".to_string()),
            ],
        };

        let wrapper = LogLineWrapper::new(line, Ustr::from("TRADER-001"));
        let json = wrapper.get_json();

        let parsed: Value = serde_json::from_str(json.trim()).unwrap();
        assert_eq!(parsed["component"], "RiskEngine");
        assert_eq!(parsed["message"], "Order filled");
        assert_eq!(parsed["strategy_id"], "S-001");
        assert_eq!(parsed["venue"], "BINANCE");
    }

    #[rstest]
    fn test_log_line_wrapper_json_no_fields_has_no_extra_keys() {
        let line = LogLine {
            timestamp: 1_650_000_000_000_000_000.into(),
            level: log::Level::Info,
            color: LogColor::Normal,
            component: Ustr::from("Test"),
            message: "Simple".to_string(),
            fields: SmallVec::new(),
        };

        let wrapper = LogLineWrapper::new(line, Ustr::from("TRADER-001"));
        let json = wrapper.get_json();

        let parsed: Value = serde_json::from_str(json.trim()).unwrap();
        let obj = parsed.as_object().unwrap();
        assert_eq!(obj.len(), 6); // timestamp, trader_id, level, color, component, message
    }

    #[rstest]
    fn test_log_line_wrapper_json_reserved_keys_not_overwritten() {
        let line = LogLine {
            timestamp: 1_650_000_000_000_000_000.into(),
            level: log::Level::Warn,
            color: LogColor::Normal,
            component: Ustr::from("Test"),
            message: "Real message".to_string(),
            fields: smallvec::smallvec![
                (Ustr::from("level"), "FAKE".to_string()),
                (Ustr::from("message"), "injected".to_string()),
                (Ustr::from("timestamp"), "bogus".to_string()),
                (Ustr::from("venue"), "BINANCE".to_string()),
            ],
        };

        let wrapper = LogLineWrapper::new(line, Ustr::from("TRADER-001"));
        let json = wrapper.get_json();
        let parsed: Value = serde_json::from_str(json.trim()).unwrap();

        assert_eq!(parsed["level"], "WARN");
        assert_eq!(parsed["message"], "Real message");
        assert_ne!(parsed["timestamp"], "bogus");
        assert_eq!(parsed["venue"], "BINANCE");
    }

    #[rstest]
    fn test_log_line_wrapper_json_duplicate_extra_fields_last_value_wins() {
        let line = LogLine {
            timestamp: 1_650_000_000_000_000_000.into(),
            level: log::Level::Info,
            color: LogColor::Normal,
            component: Ustr::from("Test"),
            message: "Duplicate field".to_string(),
            fields: smallvec::smallvec![
                (Ustr::from("venue"), "BINANCE".to_string()),
                (Ustr::from("venue"), "OKX".to_string()),
            ],
        };

        let wrapper = LogLineWrapper::new(line, Ustr::from("TRADER-001"));
        let json = wrapper.get_json();
        let parsed: Value = serde_json::from_str(json.trim()).unwrap();

        assert_eq!(json.matches("\"venue\"").count(), 1);
        assert_eq!(parsed["venue"], "OKX");
    }

    /// Converts the module-level map to a vector sorted by descending path length.
    fn sorted_module_filters(map: AHashMap<Ustr, LevelFilter>) -> Vec<(Ustr, LevelFilter)> {
        let mut v: Vec<_> = map.into_iter().collect();
        v.sort_by_key(|b| std::cmp::Reverse(b.0.len()));
        v
    }

    #[rstest]
    fn test_filter_no_filters_passes_all() {
        let module_filters = vec![];
        let component_level = AHashMap::new();

        assert!(!should_filter_log(
            &Ustr::from("anything"),
            Level::Trace,
            &module_filters,
            &component_level,
            false
        ));
    }

    #[rstest]
    fn test_filter_component_exact_match() {
        let module_filters = vec![];
        let component_level = AHashMap::from_iter([(Ustr::from("RiskEngine"), LevelFilter::Error)]);

        assert!(should_filter_log(
            &Ustr::from("RiskEngine"),
            Level::Info,
            &module_filters,
            &component_level,
            false
        ));
        assert!(!should_filter_log(
            &Ustr::from("RiskEngine"),
            Level::Error,
            &module_filters,
            &component_level,
            false
        ));
        assert!(!should_filter_log(
            &Ustr::from("Portfolio"),
            Level::Info,
            &module_filters,
            &component_level,
            false
        ));
    }

    #[rstest]
    fn test_filter_module_prefix_match() {
        let module_filters = vec![(Ustr::from("nautilus_okx::websocket"), LevelFilter::Debug)];
        let component_level = AHashMap::new();

        assert!(!should_filter_log(
            &Ustr::from("nautilus_okx::websocket"),
            Level::Debug,
            &module_filters,
            &component_level,
            false
        ));
        assert!(!should_filter_log(
            &Ustr::from("nautilus_okx::websocket::handler"),
            Level::Debug,
            &module_filters,
            &component_level,
            false
        ));
        assert!(should_filter_log(
            &Ustr::from("nautilus_okx::websocket::handler"),
            Level::Trace,
            &module_filters,
            &component_level,
            false
        ));
        assert!(!should_filter_log(
            &Ustr::from("nautilus_binance::data"),
            Level::Trace,
            &module_filters,
            &component_level,
            false
        ));
    }

    #[rstest]
    fn test_filter_longest_prefix_wins() {
        let module_filters = sorted_module_filters(AHashMap::from_iter([
            (Ustr::from("nautilus_okx"), LevelFilter::Error),
            (Ustr::from("nautilus_okx::websocket"), LevelFilter::Debug),
        ]));
        let component_level = AHashMap::new();

        assert!(!should_filter_log(
            &Ustr::from("nautilus_okx::websocket::handler"),
            Level::Debug,
            &module_filters,
            &component_level,
            false
        ));
        assert!(should_filter_log(
            &Ustr::from("nautilus_okx::data"),
            Level::Debug,
            &module_filters,
            &component_level,
            false
        ));
        assert!(!should_filter_log(
            &Ustr::from("nautilus_okx::data"),
            Level::Error,
            &module_filters,
            &component_level,
            false
        ));
    }

    #[rstest]
    fn test_filter_module_precedence_over_component() {
        let module_filters = vec![(Ustr::from("nautilus_okx::websocket"), LevelFilter::Debug)];
        let component_level =
            AHashMap::from_iter([(Ustr::from("nautilus_okx::websocket"), LevelFilter::Error)]);

        assert!(!should_filter_log(
            &Ustr::from("nautilus_okx::websocket"),
            Level::Debug,
            &module_filters,
            &component_level,
            false
        ));
    }

    #[rstest]
    fn test_filter_log_components_only_blocks_unknown() {
        let module_filters = vec![];
        let component_level = AHashMap::from_iter([(Ustr::from("RiskEngine"), LevelFilter::Debug)]);

        assert!(should_filter_log(
            &Ustr::from("Portfolio"),
            Level::Info,
            &module_filters,
            &component_level,
            true
        ));
        assert!(!should_filter_log(
            &Ustr::from("RiskEngine"),
            Level::Info,
            &module_filters,
            &component_level,
            true
        ));
    }

    #[rstest]
    fn test_filter_log_components_only_with_module() {
        let module_filters = vec![(Ustr::from("nautilus_okx"), LevelFilter::Debug)];
        let component_level = AHashMap::new();

        assert!(!should_filter_log(
            &Ustr::from("nautilus_okx::websocket"),
            Level::Debug,
            &module_filters,
            &component_level,
            true
        ));
        assert!(should_filter_log(
            &Ustr::from("nautilus_binance::data"),
            Level::Debug,
            &module_filters,
            &component_level,
            true
        ));
    }

    #[rstest]
    fn test_filter_level_comparison() {
        let module_filters = vec![];
        let component_level = AHashMap::from_iter([(Ustr::from("Test"), LevelFilter::Warn)]);

        assert!(!should_filter_log(
            &Ustr::from("Test"),
            Level::Error,
            &module_filters,
            &component_level,
            false
        ));
        assert!(!should_filter_log(
            &Ustr::from("Test"),
            Level::Warn,
            &module_filters,
            &component_level,
            false
        ));
        assert!(should_filter_log(
            &Ustr::from("Test"),
            Level::Info,
            &module_filters,
            &component_level,
            false
        ));
        assert!(should_filter_log(
            &Ustr::from("Test"),
            Level::Debug,
            &module_filters,
            &component_level,
            false
        ));
        assert!(should_filter_log(
            &Ustr::from("Test"),
            Level::Trace,
            &module_filters,
            &component_level,
            false
        ));
    }

    // These tests use global logging state (one logger per process).
    // They run correctly with cargo-nextest which isolates each test in its own process.
    //
    // Gated out under `cfg(madsim)`: every test here drives the file-logging writer
    // thread, which is itself gated out under simulation (see `Logger::init_with_config`),
    // so log events are dropped and these tests would either hang on `wait_until` or
    // assert against an empty log file. Logging is outside the determinism contract.
    #[cfg(not(all(feature = "simulation", madsim)))]
    mod serial_tests {
        use std::{sync::atomic::Ordering, time::Duration};

        use super::*;
        use crate::{
            logging::{
                LOGGING_BYPASSED, logging_clock_set_static_mode, logging_clock_set_static_time,
                logging_is_initialized, logging_set_bypass, logging_sync_to_disk,
            },
            testing::wait_until,
        };

        #[rstest]
        fn test_shutdown_on_error_records_once_then_rearms() {
            disarm_shutdown_on_error();

            let (tx, _rx) = std::sync::mpsc::channel();
            let logger = Logger::new_for_benchmark(LoggerConfig::default(), tx);

            arm_shutdown_on_error(false);
            let args = format_args!("Disabled error");
            let record = log::Record::builder()
                .args(args)
                .level(Level::Error)
                .target("RunComponent")
                .build();
            log::Log::log(&logger, &record);
            assert_eq!(take_shutdown_on_error_trigger(), None);

            arm_shutdown_on_error(true);
            let args = format_args!("First error");
            let record = log::Record::builder()
                .args(args)
                .level(Level::Error)
                .target("RunComponent")
                .build();
            log::Log::log(&logger, &record);

            let args = format_args!("Second error");
            let record = log::Record::builder()
                .args(args)
                .level(Level::Error)
                .target("RunComponent")
                .build();
            log::Log::log(&logger, &record);

            let first = take_shutdown_on_error_trigger().unwrap();
            assert_eq!(first.component, Ustr::from("RunComponent"));
            assert_eq!(first.message, "First error");
            assert_eq!(take_shutdown_on_error_trigger(), None);

            arm_shutdown_on_error(true);
            let args = format_args!("Third error");
            let record = log::Record::builder()
                .args(args)
                .level(Level::Error)
                .target("RunComponent")
                .build();
            log::Log::log(&logger, &record);

            let third = take_shutdown_on_error_trigger().unwrap();
            assert_eq!(third.component, Ustr::from("RunComponent"));
            assert_eq!(third.message, "Third error");

            let (tx, rx) = std::sync::mpsc::channel();

            let logger = Logger::new_for_benchmark(
                LoggerConfig {
                    log_components_only: true,
                    ..Default::default()
                },
                tx,
            );

            arm_shutdown_on_error(true);
            let args = format_args!("Filtered error");
            let record = log::Record::builder()
                .args(args)
                .level(Level::Error)
                .target("FilteredComponent")
                .build();
            log::Log::log(&logger, &record);

            let trigger = take_shutdown_on_error_trigger().unwrap();
            assert_eq!(trigger.component, Ustr::from("FilteredComponent"));
            assert_eq!(trigger.message, "Filtered error");
            assert!(matches!(
                rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            disarm_shutdown_on_error();
        }

        #[rstest]
        fn test_shutdown_on_error_records_bypassed_error() {
            LOGGING_BYPASSED.store(false, Ordering::Relaxed);
            disarm_shutdown_on_error();

            let (tx, rx) = std::sync::mpsc::channel();
            let logger = Logger::new_for_benchmark(LoggerConfig::default(), tx);
            let metadata = log::Metadata::builder()
                .level(Level::Error)
                .target("BypassedComponent")
                .build();

            logging_set_bypass();
            arm_shutdown_on_error(false);
            assert!(!log::Log::enabled(&logger, &metadata));

            arm_shutdown_on_error(true);
            assert!(log::Log::enabled(&logger, &metadata));

            let args = format_args!("Bypassed error");
            let record = log::Record::builder()
                .args(args)
                .level(Level::Error)
                .target("BypassedComponent")
                .build();
            log::Log::log(&logger, &record);

            let trigger = take_shutdown_on_error_trigger().unwrap();
            assert_eq!(trigger.component, Ustr::from("BypassedComponent"));
            assert_eq!(trigger.message, "Bypassed error");
            assert!(matches!(
                rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));

            LOGGING_BYPASSED.store(false, Ordering::Relaxed);
            disarm_shutdown_on_error();
        }

        #[rstest]
        fn test_shutdown_on_error_failed_drain_keeps_trigger_pending() {
            LOGGING_BYPASSED.store(false, Ordering::Relaxed);
            disarm_shutdown_on_error();

            let (tx, _rx) = std::sync::mpsc::channel();
            let logger = Logger::new_for_benchmark(LoggerConfig::default(), tx);

            arm_shutdown_on_error(true);
            let args = format_args!("Pending error");
            let record = log::Record::builder()
                .args(args)
                .level(Level::Error)
                .target("PendingComponent")
                .build();
            log::Log::log(&logger, &record);

            let drained = try_drain_shutdown_on_error_trigger(|trigger| {
                assert_eq!(trigger.component, Ustr::from("PendingComponent"));
                assert_eq!(trigger.message, "Pending error");
                false
            });

            assert!(!drained);

            let trigger = take_shutdown_on_error_trigger().unwrap();
            assert_eq!(trigger.component, Ustr::from("PendingComponent"));
            assert_eq!(trigger.message, "Pending error");
            disarm_shutdown_on_error();
        }

        #[rstest]
        fn test_logging_to_file() {
            let config = LoggerConfig {
                fileout_level: LevelFilter::Debug,
                ..Default::default()
            };

            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let log_guard = Logger::init_with_config(
                TraderId::from("TRADER-001"),
                UUID4::new(),
                config,
                file_config,
            );

            logging_clock_set_static_mode();
            logging_clock_set_static_time(1_650_000_000_000_000);

            log::info!(
                component = "RiskEngine";
                "This is a test"
            );

            let mut log_contents = String::new();

            wait_until(
                || {
                    std::fs::read_dir(&temp_dir)
                        .expect("Failed to read directory")
                        .filter_map(Result::ok)
                        .any(|entry| entry.path().is_file())
                },
                Duration::from_secs(3),
            );

            drop(log_guard); // Ensure log buffers are flushed

            wait_until(
                || {
                    let log_file_path = std::fs::read_dir(&temp_dir)
                        .expect("Failed to read directory")
                        .filter_map(Result::ok)
                        .find(|entry| entry.path().is_file())
                        .expect("No files found in directory")
                        .path();
                    log_contents = std::fs::read_to_string(log_file_path)
                        .expect("Error while reading log file");
                    !log_contents.is_empty()
                },
                Duration::from_secs(3),
            );

            assert_eq!(
                log_contents,
                "1970-01-20T02:20:00.000000000Z [INFO] TRADER-001.RiskEngine: This is a test\n"
            );
        }

        #[rstest]
        fn test_logging_sync_to_disk_flushes_fast_flush_policy() {
            let config = LoggerConfig {
                fileout_level: LevelFilter::Debug,
                fileout_sync_on_flush: false,
                ..Default::default()
            };

            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let log_guard = Logger::init_with_config(
                TraderId::from("TRADER-SYNC"),
                UUID4::new(),
                config,
                file_config,
            )
            .expect("Failed to initialize logger");

            logging_clock_set_static_mode();
            logging_clock_set_static_time(1_650_000_000_000_000);

            log::info!(
                component = "RiskEngine";
                "sync me"
            );

            logging_sync_to_disk().expect("sync-to-disk should succeed");

            let log_file_path = std::fs::read_dir(&temp_dir)
                .expect("Failed to read directory")
                .filter_map(Result::ok)
                .find(|entry| entry.path().is_file())
                .expect("No files found in directory")
                .path();
            let log_contents =
                std::fs::read_to_string(log_file_path).expect("Error while reading log file");

            assert!(log_contents.contains("sync me"));

            drop(log_guard);
        }

        #[rstest]
        fn test_logging_to_file_flushes_without_sync() {
            let config = LoggerConfig {
                stdout_level: LevelFilter::Off,
                fileout_level: LevelFilter::Info,
                ..Default::default()
            };

            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let log_guard = Logger::init_with_config(
                TraderId::from("TRADER-FLUSH"),
                UUID4::new(),
                config,
                file_config,
            )
            .expect("Failed to initialize logger");

            log::info!(component = "RiskEngine"; "flushed on interval");

            // No sync or guard drop: the line must reach the file through the interval flush
            wait_until(
                || {
                    std::fs::read_dir(&temp_dir)
                        .expect("Failed to read directory")
                        .filter_map(Result::ok)
                        .filter(|entry| entry.path().is_file())
                        .any(|entry| {
                            std::fs::read_to_string(entry.path())
                                .is_ok_and(|contents| contents.contains("flushed on interval"))
                        })
                },
                Duration::from_secs(3),
            );

            drop(log_guard);
        }

        #[rstest]
        fn test_init_returns_error_when_log_directory_is_unusable() {
            let config = LoggerConfig {
                stdout_level: LevelFilter::Off,
                fileout_level: LevelFilter::Info,
                ..Default::default()
            };

            let temp_dir = tempdir().expect("Failed to create temporary directory");
            let blocking_file = temp_dir.path().join("not_a_directory");
            std::fs::write(&blocking_file, "").expect("Failed to create blocking file");

            let error = Logger::init_with_config(
                TraderId::from("TRADER-FAIL"),
                UUID4::new(),
                config.clone(),
                FileWriterConfig {
                    directory: Some(blocking_file.to_str().unwrap().to_string()),
                    ..Default::default()
                },
            )
            .expect_err("init must fail when the log directory cannot be created");

            assert_eq!(
                error.to_string(),
                format!("failed to create log directory {}", blocking_file.display())
            );
            assert!(!logging_is_initialized());

            // A failed init leaves the lifecycle open for a corrected retry
            let log_guard = Logger::init_with_config(
                TraderId::from("TRADER-FAIL"),
                UUID4::new(),
                config,
                FileWriterConfig {
                    directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                    ..Default::default()
                },
            )
            .expect("init with a usable directory must succeed after a failed attempt");

            assert!(logging_is_initialized());

            drop(log_guard);
        }

        #[rstest]
        fn test_recv_event_flushes_file_after_a_batch_of_queued_events() {
            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let file_writer = FileWriter::new(
                "TRADER-001".to_string(),
                "instance-123".to_string(),
                file_config,
                LevelFilter::Info,
                false,
                false,
            )
            .expect("Failed to create file writer");
            let mut file_writer_opt = Some(file_writer);
            let (tx, rx) = std::sync::mpsc::channel();

            // Console-only traffic: queued events that never fill the file buffer
            for _ in 0..=FILE_FLUSH_CHECK_EVENTS {
                tx.send(LogEvent::Flush).unwrap();
            }

            file_writer_opt
                .as_mut()
                .unwrap()
                .write("pending file line\n");
            let mut file_flush_due = Instant::now();
            let mut queued_since_check = 0;

            let log_contents = || {
                let entry = std::fs::read_dir(&temp_dir)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap();
                std::fs::read_to_string(entry.path()).unwrap()
            };

            for _ in 1..FILE_FLUSH_CHECK_EVENTS {
                Logger::recv_event(
                    &rx,
                    &mut file_writer_opt,
                    &mut file_flush_due,
                    &mut queued_since_check,
                )
                .unwrap();
            }

            let contents_before_check = log_contents();
            Logger::recv_event(
                &rx,
                &mut file_writer_opt,
                &mut file_flush_due,
                &mut queued_since_check,
            )
            .unwrap();

            assert_eq!(contents_before_check, "");
            assert_eq!(log_contents(), "pending file line\n");
            assert_eq!(queued_since_check, 0);
            assert!(
                rx.try_recv().is_ok(),
                "the flush must happen while events are still queued"
            );
        }

        #[rstest]
        fn test_last_guard_drop_syncs_backlog_tail() {
            const N: usize = 1000;

            // Configure file logging at Info level
            let config = LoggerConfig {
                stdout_level: LevelFilter::Off,
                fileout_level: LevelFilter::Info,
                ..Default::default()
            };

            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let log_guard = Logger::init_with_config(
                TraderId::from("TRADER-TAIL"),
                UUID4::new(),
                config,
                file_config,
            )
            .expect("Failed to initialize logger");

            // Use static time for reproducibility
            logging_clock_set_static_mode();
            logging_clock_set_static_time(1_700_000_000_000_000);

            // Enqueue a known number of messages synchronously
            for i in 0..N {
                log::info!(component = "TailDrain"; "BacklogTest {i}");
            }

            // Drop the last guard to synchronously flush and sync pending messages.
            drop(log_guard);

            // Wait until the file exists and contains at least N lines with our marker
            let mut count = 0_usize;
            wait_until(
                || {
                    if let Some(log_file) = std::fs::read_dir(&temp_dir)
                        .expect("Failed to read directory")
                        .filter_map(Result::ok)
                        .find(|entry| entry.path().is_file())
                    {
                        let log_file_path = log_file.path();
                        if let Ok(contents) = std::fs::read_to_string(log_file_path) {
                            count = contents
                                .lines()
                                .filter(|l| l.contains("BacklogTest "))
                                .count();
                            count >= N
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                },
                Duration::from_secs(5),
            );

            assert_eq!(count, N, "Expected all pending messages to be written");
        }

        #[rstest]
        fn test_log_component_level_filtering() {
            let config =
                LoggerConfig::from_spec("stdout=Info;fileout=Debug;RiskEngine=Error").unwrap();

            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let log_guard = Logger::init_with_config(
                TraderId::from("TRADER-001"),
                UUID4::new(),
                config,
                file_config,
            );

            logging_clock_set_static_mode();
            logging_clock_set_static_time(1_650_000_000_000_000);

            log::info!(
                component = "RiskEngine";
                "This is a test"
            );

            drop(log_guard); // Ensure log buffers are flushed

            wait_until(
                || {
                    if let Some(log_file) = std::fs::read_dir(&temp_dir)
                        .expect("Failed to read directory")
                        .filter_map(Result::ok)
                        .find(|entry| entry.path().is_file())
                    {
                        let log_file_path = log_file.path();
                        let log_contents = std::fs::read_to_string(log_file_path)
                            .expect("Error while reading log file");
                        !log_contents.contains("RiskEngine")
                    } else {
                        false
                    }
                },
                Duration::from_secs(3),
            );

            assert!(
                std::fs::read_dir(&temp_dir)
                    .expect("Failed to read directory")
                    .filter_map(Result::ok)
                    .any(|entry| entry.path().is_file()),
                "Log file exists"
            );
        }

        #[rstest]
        fn test_logging_to_file_in_json_format() {
            let config =
                LoggerConfig::from_spec("stdout=Info;is_colored;fileout=Debug;RiskEngine=Info")
                    .unwrap();

            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                file_format: Some("json".to_string()),
                ..Default::default()
            };

            let log_guard = Logger::init_with_config(
                TraderId::from("TRADER-001"),
                UUID4::new(),
                config,
                file_config,
            );

            logging_clock_set_static_mode();
            logging_clock_set_static_time(1_650_000_000_000_000);

            log::info!(
                component = "RiskEngine";
                "This is a test"
            );

            let mut log_contents = String::new();

            drop(log_guard); // Ensure log buffers are flushed

            wait_until(
                || {
                    if let Some(log_file) = std::fs::read_dir(&temp_dir)
                        .expect("Failed to read directory")
                        .filter_map(Result::ok)
                        .find(|entry| entry.path().is_file())
                    {
                        let log_file_path = log_file.path();
                        log_contents = std::fs::read_to_string(log_file_path)
                            .expect("Error while reading log file");
                        !log_contents.is_empty()
                    } else {
                        false
                    }
                },
                Duration::from_secs(3),
            );

            assert_eq!(
                log_contents,
                "{\"timestamp\":\"1970-01-20T02:20:00.000000000Z\",\"trader_id\":\"TRADER-001\",\"level\":\"INFO\",\"color\":\"NORMAL\",\"component\":\"RiskEngine\",\"message\":\"This is a test\"}\n"
            );
        }

        #[rstest]
        fn test_init_sets_logging_is_initialized_flag() {
            let config = LoggerConfig::default();
            let file_config = FileWriterConfig::default();

            let guard = Logger::init_with_config(
                TraderId::from("TRADER-001"),
                UUID4::new(),
                config,
                file_config,
            );
            assert!(guard.is_ok());
            assert!(logging_is_initialized());

            drop(guard);
            assert!(logging_is_initialized());
        }

        #[rstest]
        fn test_init_returns_error_when_log_guard_limit_reached() {
            let guard = Logger::init_with_config(
                TraderId::from("TRADER-001"),
                UUID4::new(),
                LoggerConfig::default(),
                FileWriterConfig::default(),
            )
            .expect("Failed to initialize logger");

            LOGGING_GUARDS_ACTIVE.store(u8::MAX, Ordering::SeqCst);
            let result = Logger::init_with_config(
                TraderId::from("TRADER-001"),
                UUID4::new(),
                LoggerConfig::default(),
                FileWriterConfig::default(),
            );
            LOGGING_GUARDS_ACTIVE.store(1, Ordering::SeqCst);
            drop(guard);

            assert_eq!(
                result.unwrap_err().to_string(),
                "Logging already initialized but new guard could not be created"
            );
        }

        #[rstest]
        fn test_reinit_after_guard_drop_returns_live_guard() {
            let config = LoggerConfig::default();
            let file_config = FileWriterConfig::default();

            let guard1 = Logger::init_with_config(
                TraderId::from("TRADER-001"),
                UUID4::new(),
                config.clone(),
                file_config.clone(),
            );
            assert!(guard1.is_ok());
            drop(guard1);

            let guard2 = Logger::init_with_config(
                TraderId::from("TRADER-002"),
                UUID4::new(),
                config,
                file_config,
            );
            assert!(guard2.is_ok());
        }

        #[rstest]
        fn test_bypass_before_init_prevents_logging() {
            logging_set_bypass();
            assert!(LOGGING_BYPASSED.load(Ordering::Relaxed));

            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let config = LoggerConfig {
                fileout_level: LevelFilter::Debug,
                ..Default::default()
            };

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let guard = Logger::init_with_config(
                TraderId::from("TRADER-001"),
                UUID4::new(),
                config,
                file_config,
            );
            assert!(guard.is_ok());

            log::info!(
                component = "TestComponent";
                "This should be bypassed"
            );
            std::thread::sleep(Duration::from_millis(100));
            drop(guard);

            assert!(LOGGING_BYPASSED.load(Ordering::Relaxed));
        }

        #[rstest]
        fn test_module_level_filtering() {
            // Configure module-level filters (note: requires :: to be a module filter):
            // - nautilus::adapters=Warn (general adapter logs at Warn+)
            // - nautilus::adapters::okx=Debug (OKX adapter logs at Debug+)
            let config = LoggerConfig::from_spec(
                "stdout=Off;fileout=Trace;nautilus::adapters=Warn;nautilus::adapters::okx=Debug",
            )
            .unwrap();

            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let log_guard = Logger::init_with_config(
                TraderId::from("TRADER-MOD"),
                UUID4::new(),
                config,
                file_config,
            )
            .expect("Failed to initialize logger");

            logging_clock_set_static_mode();
            logging_clock_set_static_time(1_650_000_000_000_000);

            // Log from nautilus::adapters::okx::websocket - should pass (Debug allowed)
            log::debug!(
                component = "nautilus::adapters::okx::websocket";
                "OKX debug message"
            );

            // Log from nautilus::adapters::okx - should pass (Debug allowed)
            log::info!(
                component = "nautilus::adapters::okx";
                "OKX info message"
            );

            // Log from nautilus::adapters::binance - should be filtered (only Warn+ allowed)
            log::info!(
                component = "nautilus::adapters::binance";
                "Binance info message SHOULD NOT APPEAR"
            );

            // Log from nautilus::adapters::binance at Warn - should pass
            log::warn!(
                component = "nautilus::adapters::binance";
                "Binance warn message"
            );

            // Log from unrelated component - should pass (no filter)
            log::trace!(
                component = "Portfolio";
                "Portfolio trace message"
            );

            drop(log_guard);

            wait_until(
                || {
                    std::fs::read_dir(&temp_dir)
                        .expect("Failed to read directory")
                        .filter_map(Result::ok)
                        .any(|entry| entry.path().is_file())
                },
                Duration::from_secs(3),
            );

            let log_file_path = std::fs::read_dir(&temp_dir)
                .expect("Failed to read directory")
                .filter_map(Result::ok)
                .find(|entry| entry.path().is_file())
                .expect("No log file found")
                .path();

            let log_contents =
                std::fs::read_to_string(log_file_path).expect("Error reading log file");

            assert!(
                log_contents.contains("OKX debug message"),
                "OKX debug should pass (longer prefix wins)"
            );
            assert!(
                log_contents.contains("OKX info message"),
                "OKX info should pass"
            );
            assert!(
                log_contents.contains("Binance warn message"),
                "Binance warn should pass"
            );
            assert!(
                log_contents.contains("Portfolio trace message"),
                "Unfiltered component should pass"
            );
            assert!(
                !log_contents.contains("SHOULD NOT APPEAR"),
                "Binance info should be filtered (adapters=Warn)"
            );
        }

        #[rstest]
        fn test_logging_to_file_with_kv_fields() {
            let config = LoggerConfig {
                fileout_level: LevelFilter::Debug,
                ..Default::default()
            };

            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let log_guard = Logger::init_with_config(
                TraderId::from("TRADER-001"),
                UUID4::new(),
                config,
                file_config,
            );

            logging_clock_set_static_mode();
            logging_clock_set_static_time(1_650_000_000_000_000);

            log::info!(
                component = "DataEngine",
                venue = "BINANCE",
                product_type = "SPOT";
                "WebSocket connected"
            );

            let mut log_contents = String::new();

            drop(log_guard);

            wait_until(
                || {
                    if let Some(log_file) = std::fs::read_dir(&temp_dir)
                        .expect("Failed to read directory")
                        .filter_map(Result::ok)
                        .find(|entry| entry.path().is_file())
                    {
                        log_contents = std::fs::read_to_string(log_file.path())
                            .expect("Error while reading log file");
                        !log_contents.is_empty()
                    } else {
                        false
                    }
                },
                Duration::from_secs(3),
            );

            assert!(
                log_contents.contains("WebSocket connected"),
                "Message should be present"
            );
            assert!(
                log_contents.contains("venue=BINANCE"),
                "venue field should appear in output, was:\n{log_contents}"
            );
            assert!(
                log_contents.contains("product_type=SPOT"),
                "product_type field should appear in output, was:\n{log_contents}"
            );
        }

        #[rstest]
        fn test_logging_to_file_json_with_kv_fields() {
            let config =
                LoggerConfig::from_spec("stdout=Off;fileout=Debug;DataEngine=Debug").unwrap();

            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                file_format: Some("json".to_string()),
                ..Default::default()
            };

            let log_guard = Logger::init_with_config(
                TraderId::from("TRADER-001"),
                UUID4::new(),
                config,
                file_config,
            );

            logging_clock_set_static_mode();
            logging_clock_set_static_time(1_650_000_000_000_000);

            log::info!(
                component = "DataEngine",
                venue = "BINANCE",
                order_id = "O-12345";
                "Order filled"
            );

            let mut log_contents = String::new();

            drop(log_guard);

            wait_until(
                || {
                    if let Some(log_file) = std::fs::read_dir(&temp_dir)
                        .expect("Failed to read directory")
                        .filter_map(Result::ok)
                        .find(|entry| entry.path().is_file())
                    {
                        log_contents = std::fs::read_to_string(log_file.path())
                            .expect("Error while reading log file");
                        !log_contents.is_empty()
                    } else {
                        false
                    }
                },
                Duration::from_secs(3),
            );

            let parsed: serde_json::Value =
                serde_json::from_str(log_contents.trim()).expect("Should be valid JSON");
            assert_eq!(parsed["component"], "DataEngine");
            assert_eq!(parsed["message"], "Order filled");
            assert_eq!(parsed["venue"], "BINANCE");
            assert_eq!(parsed["order_id"], "O-12345");
        }
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    mod lifecycle_tests {
        use std::{
            path::Path,
            process::Command,
            sync::{Arc, Barrier},
        };

        use super::*;
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        use crate::logging::ensure_logging_initialized;
        use crate::logging::{
            logging_clear_bypass, logging_is_initialized, logging_set_bypass, logging_shutdown,
            logging_sync_to_disk,
        };

        const LIFECYCLE_CHILD_ENV: &str = "NAUTILUS_LOGGER_LIFECYCLE_CHILD";

        fn in_lifecycle_child(marker: &str) -> bool {
            std::env::var(LIFECYCLE_CHILD_ENV).as_deref() == Ok(marker)
        }

        fn run_lifecycle_child(test_name: &str, marker: &str) {
            let output = Command::new(std::env::current_exe().expect("test executable must exist"))
                .arg(test_name)
                .arg("--nocapture")
                .arg("--test-threads=1")
                .env(LIFECYCLE_CHILD_ENV, marker)
                .output()
                .expect("lifecycle child process must start");

            assert!(
                output.status.success(),
                "lifecycle child failed with {}\nstdout:\n{}\nstderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }

        fn read_messages(path: &Path) -> Vec<String> {
            let contents = std::fs::read_to_string(path).expect("log file must be readable");
            contents
                .lines()
                .map(|line| line.split_once(" [INFO] ").unwrap().1.to_owned())
                .collect()
        }

        #[rstest]
        fn test_init_publish_boundary_serializes_guard_acquisition() {
            const MARKER: &str = "init-publish-boundary";

            if !in_lifecycle_child(MARKER) {
                run_lifecycle_child(
                    "test_init_publish_boundary_serializes_guard_acquisition",
                    MARKER,
                );
                return;
            }

            let (publish_reached_tx, publish_reached_rx) = std::sync::mpsc::channel();
            let (publish_resume_tx, publish_resume_rx) = std::sync::mpsc::channel();
            *INIT_PUBLISH_HOOK.lock() = Some(InitPublishHook {
                reached: publish_reached_tx,
                resume: publish_resume_rx,
            });

            let init_thread = std::thread::spawn(|| {
                Logger::init_with_config(
                    TraderId::from("TRADER-BOUNDARY"),
                    UUID4::new(),
                    LoggerConfig {
                        stdout_level: LevelFilter::Off,
                        ..Default::default()
                    },
                    FileWriterConfig::default(),
                )
            });

            publish_reached_rx
                .recv()
                .expect("initializer must reach the install/publish boundary");

            // This seam proves initialization retains LOGGER_LIFECYCLE through publication.
            // Public LogGuard::new() coverage belongs to the contention and sequential tests.
            assert!(
                matches!(
                    LogGuard::try_new_for_test(),
                    TestGuardAcquire::LifecycleBusy
                ),
                "initializer must hold the lifecycle mutex before sender publication completes"
            );

            publish_resume_tx
                .send(())
                .expect("initializer must resume publication");
            let init_guard = init_thread
                .join()
                .expect("initializer thread must not panic")
                .expect("initialization must succeed");

            let TestGuardAcquire::Acquired(Some(second_guard)) = LogGuard::try_new_for_test()
            else {
                panic!("publication must release the lifecycle mutex and expose a valid guard");
            };

            drop((init_guard, second_guard));
            logging_shutdown();
        }

        #[rstest]
        fn test_concurrent_init_high_contention() {
            const MARKER: &str = "concurrent-init";
            const THREADS: usize = 64;

            if !in_lifecycle_child(MARKER) {
                run_lifecycle_child("test_concurrent_init_high_contention", MARKER);
                return;
            }

            let barrier = Arc::new(Barrier::new(THREADS));
            let mut threads = Vec::with_capacity(THREADS);
            for index in 0..THREADS {
                let barrier = Arc::clone(&barrier);
                threads.push(std::thread::spawn(move || {
                    barrier.wait();
                    Logger::init_with_config(
                        TraderId::from(format!("TRADER-{index:02}")),
                        UUID4::new(),
                        LoggerConfig {
                            stdout_level: LevelFilter::Off,
                            ..Default::default()
                        },
                        FileWriterConfig::default(),
                    )
                }));
            }

            let guards = threads
                .into_iter()
                .map(|thread| {
                    thread
                        .join()
                        .expect("initializer thread must not panic")
                        .expect("every concurrent initialization must return a guard")
                })
                .collect::<Vec<_>>();

            logging_sync_to_disk().expect("logging sync must succeed after concurrent init");
            drop(guards);
            logging_shutdown();
        }

        #[rstest]
        fn test_sequential_init_reuses_live_worker_and_original_file() {
            const MARKER: &str = "sequential-init";

            if !in_lifecycle_child(MARKER) {
                run_lifecycle_child(
                    "test_sequential_init_reuses_live_worker_and_original_file",
                    MARKER,
                );
                return;
            }

            let temp_dir = tempdir().expect("temporary directory must be created");

            let config = LoggerConfig {
                stdout_level: LevelFilter::Off,
                fileout_level: LevelFilter::Info,
                ..Default::default()
            };

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                file_name: Some("original".to_string()),
                ..Default::default()
            };

            let log_path = temp_dir.path().join("original.log");

            let first_guard = Logger::init_with_config(
                TraderId::from("TRADER-SEQUENTIAL"),
                UUID4::new(),
                config,
                file_config,
            )
            .expect("first initialization must succeed");
            log::info!(component = "LifecycleTest"; "First session");

            let alternate_config = LoggerConfig {
                stdout_level: LevelFilter::Off,
                fileout_level: LevelFilter::Off,
                ..Default::default()
            };

            let alternate_file = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                file_name: Some("alternate".to_string()),
                ..Default::default()
            };

            let overlapping_guard = Logger::init_with_config(
                TraderId::from("TRADER-OVERLAPPING"),
                UUID4::new(),
                alternate_config.clone(),
                alternate_file.clone(),
            )
            .expect("overlapping initialization must return a live guard");
            log::info!(component = "LifecycleTest"; "Overlapping guard");
            drop(first_guard);
            log::info!(component = "LifecycleTest"; "Remaining guard");
            drop(overlapping_guard);

            assert!(logging_is_initialized());
            assert!(is_running());

            let first_messages = [
                "TRADER-SEQUENTIAL.LifecycleTest: First session",
                "TRADER-SEQUENTIAL.LifecycleTest: Overlapping guard",
                "TRADER-SEQUENTIAL.LifecycleTest: Remaining guard",
            ];

            assert_eq!(read_messages(&log_path), first_messages);

            log::info!(component = "LifecycleTest"; "Between sessions");
            let second_guard = Logger::init_with_config(
                TraderId::from("TRADER-NEXT"),
                UUID4::new(),
                alternate_config,
                alternate_file,
            )
            .expect("second initialization must return a live guard");
            log::info!(component = "LifecycleTest"; "Second session");
            logging_sync_to_disk().expect("logging sync must succeed after re-acquisition");

            assert_eq!(
                read_messages(&log_path),
                [
                    first_messages[0],
                    first_messages[1],
                    first_messages[2],
                    "TRADER-SEQUENTIAL.LifecycleTest: Between sessions",
                    "TRADER-NEXT.LifecycleTest: Second session",
                ],
            );
            assert!(!temp_dir.path().join("alternate.log").exists());

            drop(second_guard);
            logging_shutdown();

            let error = Logger::init_with_config(
                TraderId::from("TRADER-TERMINATED"),
                UUID4::new(),
                LoggerConfig::default(),
                FileWriterConfig::default(),
            )
            .expect_err("initialization after terminal shutdown must fail");
            assert_eq!(
                error.to_string(),
                "Logging has been shut down and cannot be re-initialized"
            );
        }

        #[rstest]
        fn test_writer_preserves_attribution_across_a_queued_trader_change() {
            let directory = tempdir().unwrap();

            let config = LoggerConfig {
                stdout_level: LevelFilter::Off,
                fileout_level: LevelFilter::Info,
                ..Default::default()
            };

            let file_config = FileWriterConfig {
                directory: Some(directory.path().to_str().unwrap().to_string()),
                file_name: Some("queued".to_string()),
                ..Default::default()
            };

            let previous = TraderId::from("TRADER-PREVIOUS");
            let next = TraderId::from("TRADER-NEXT");
            let file_writer = FileWriter::new(
                previous.to_string(),
                UUID4::new().to_string(),
                file_config,
                config.fileout_level,
                config.clear_log_file,
                config.fileout_sync_on_flush,
            )
            .unwrap();
            let (tx, rx) = std::sync::mpsc::channel();

            let log = |message: &str| {
                LogEvent::Log(LogLine {
                    timestamp: UnixNanos::from(1),
                    level: Level::Info,
                    color: LogColor::Normal,
                    component: Ustr::from("LifecycleTest"),
                    message: message.to_string(),
                    fields: LogFields::new(),
                })
            };

            tx.send(log("Before queued change")).unwrap();
            tx.send(LogEvent::SetTraderId(next)).unwrap();
            tx.send(log("After queued change")).unwrap();
            tx.send(LogEvent::Close).unwrap();
            Logger::handle_messages(previous, config, Some(file_writer), rx);

            assert_eq!(
                read_messages(&directory.path().join("queued.log")),
                [
                    "TRADER-PREVIOUS.LifecycleTest: Before queued change",
                    "TRADER-NEXT.LifecycleTest: After queued change",
                ]
            );
        }

        #[rstest]
        fn test_logging_clear_bypass_resumes_local_writer() {
            const MARKER: &str = "clear-bypass";

            if !in_lifecycle_child(MARKER) {
                run_lifecycle_child("test_logging_clear_bypass_resumes_local_writer", MARKER);
                return;
            }

            logging_set_bypass();
            assert!(!logging_clear_bypass());
            assert!(LOGGING_BYPASSED.load(Ordering::Relaxed));

            let directory = tempdir().unwrap();
            let log_path = directory.path().join("runtime-bypass.jsonl");

            let config = LoggerConfig {
                stdout_level: LevelFilter::Off,
                fileout_level: LevelFilter::Info,
                ..Default::default()
            };

            let file_config = FileWriterConfig {
                directory: Some(directory.path().to_str().unwrap().to_string()),
                file_name: Some("runtime-bypass".to_string()),
                file_format: Some("json".to_string()),
                ..Default::default()
            };

            let guard = Logger::init_with_config(
                TraderId::from("TRADER-BYPASS"),
                UUID4::new(),
                config,
                file_config,
            )
            .unwrap();

            log::info!("Suppressed during startup bypass");
            assert!(logging_clear_bypass());
            log::info!("Queued before bypass");
            logging_set_bypass();
            log::info!("Suppressed during runtime bypass");
            logging_sync_to_disk().unwrap();

            let contents = std::fs::read_to_string(log_path).unwrap();
            let messages: Vec<_> = contents
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap()["message"].clone())
                .collect();
            assert_eq!(messages, [Value::from("Queued before bypass")]);
            assert!(LOGGING_BYPASSED.load(Ordering::Relaxed));

            logging_shutdown();
            assert!(!logging_clear_bypass());
            assert!(LOGGING_BYPASSED.load(Ordering::Relaxed));
            drop(guard);
        }

        #[rstest]
        fn test_bypassed_init_skips_writer() {
            const MARKER: &str = "bypassed-init";

            if !in_lifecycle_child(MARKER) {
                run_lifecycle_child("test_bypassed_init_skips_writer", MARKER);
                return;
            }

            let directory = tempdir().unwrap();

            let config = LoggerConfig {
                bypass_logging: true,
                fileout_level: LevelFilter::Info,
                ..Default::default()
            };

            let file_config = FileWriterConfig {
                directory: Some(directory.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let guard = Logger::init_with_config(
                TraderId::from("TRADER-BYPASS"),
                UUID4::new(),
                config,
                file_config,
            )
            .unwrap();

            assert!(LOGGER_HANDLE.lock().is_none());
            assert!(
                std::fs::read_dir(directory.path())
                    .unwrap()
                    .next()
                    .is_none()
            );
            assert!(logging_is_initialized());
            assert!(!logging_clear_bypass());
            assert!(LOGGING_BYPASSED.load(Ordering::Relaxed));
            let second_guard = LogGuard::new().expect("bypassed logger must support guard reuse");
            drop((guard, second_guard));
            logging_sync_to_disk().unwrap();
            logging_shutdown();
            assert!(!logging_is_initialized());
        }

        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        #[allow(
            unsafe_code,
            reason = "exercise inherited logger state across a real fork"
        )]
        #[rstest]
        fn test_inherited_writer_rejects_initialization_and_sync() {
            const MARKER: &str = "inherited-writer";
            const CHECKS_PASSED: i32 = 42;
            const EXPECTED_ERROR: &str = "Logging was initialized in another process. Use the 'spawn' multiprocessing start method";

            if !in_lifecycle_child(MARKER) {
                run_lifecycle_child(
                    "test_inherited_writer_rejects_initialization_and_sync",
                    MARKER,
                );
                return;
            }

            let trader_id = TraderId::from("TRADER-FORK");
            let instance_id = UUID4::new();

            let init = || {
                Logger::init_with_config(
                    trader_id,
                    instance_id,
                    LoggerConfig::default(),
                    FileWriterConfig::default(),
                )
            };

            let guard = init().unwrap();
            logging_sync_to_disk().unwrap();

            // SAFETY: The isolated child checks logger lifecycle calls and exits without unwinding
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed: {}", io::Error::last_os_error());

            if pid == 0 {
                // SAFETY: Caps the time the test child can wait on an inherited writer
                unsafe { libc::alarm(5) };
                drop(guard);
                let error = init().expect_err("an inherited writer cannot accept a new guard");
                assert!(error.is::<InheritedLoggingThread>());
                assert_eq!(error.to_string(), EXPECTED_ERROR);
                assert_eq!(
                    logging_sync_to_disk().unwrap_err().to_string(),
                    EXPECTED_ERROR,
                );
                assert!(LogGuard::new().is_none());
                assert!(!ensure_logging_initialized());
                logging_set_bypass();
                assert!(!logging_clear_bypass());
                assert!(LOGGING_BYPASSED.load(Ordering::Relaxed));
                logging_shutdown();
                assert!(writer_is_inherited());
                // SAFETY: End the child without running the inherited test harness or destructors
                unsafe { libc::_exit(CHECKS_PASSED) };
            }

            let mut status = 0;
            // SAFETY: The child PID is positive and status is valid writable storage
            let waited = unsafe { libc::waitpid(pid, &raw mut status, 0) };
            assert_eq!(waited, pid);
            assert!(libc::WIFEXITED(status), "forked child wait status {status}");

            // The inherited harness can exit with zero after a child panic
            assert_eq!(libc::WEXITSTATUS(status), CHECKS_PASSED);

            logging_sync_to_disk().unwrap();
            drop(guard);
            logging_shutdown();
        }

        #[cfg(unix)]
        #[rstest]
        fn test_logging_survives_closed_stderr_pipe() {
            use std::{process::Stdio, time::Duration};

            use crate::testing::wait_until;

            const MARKER: &str = "closed-stderr";

            if !in_lifecycle_child(MARKER) {
                // Close the read end of the child's stderr pipe so its ERROR writes fail with EPIPE
                let mut child =
                    Command::new(std::env::current_exe().expect("test executable must exist"))
                        .arg("test_logging_survives_closed_stderr_pipe")
                        .arg("--nocapture")
                        .arg("--test-threads=1")
                        .env(LIFECYCLE_CHILD_ENV, MARKER)
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                        .expect("lifecycle child process must start");
                drop(child.stderr.take());
                let output = child
                    .wait_with_output()
                    .expect("lifecycle child process must finish");

                assert!(
                    output.status.success(),
                    "lifecycle child failed with {}\nstdout:\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                );
                return;
            }

            wait_until(
                || io::stderr().write_all(b"\n").is_err(),
                Duration::from_secs(5),
            );

            let temp_dir = tempdir().expect("temporary directory must be created");

            let config = LoggerConfig {
                stdout_level: LevelFilter::Off,
                fileout_level: LevelFilter::Info,
                ..Default::default()
            };

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let guard = Logger::init_with_config(
                TraderId::from("TRADER-STDERR"),
                UUID4::new(),
                config,
                file_config,
            )
            .expect("initialization must succeed");
            log::error!(component = "StderrTest"; "error with closed stderr");
            log::info!(component = "StderrTest"; "info after stderr failure");
            logging_sync_to_disk().expect("logging thread must survive a closed stderr");

            let log_path = std::fs::read_dir(&temp_dir)
                .expect("log directory must be readable")
                .filter_map(Result::ok)
                .find(|entry| entry.path().is_file())
                .expect("logger must create a log file")
                .path();
            let contents = std::fs::read_to_string(log_path).expect("log file must be readable");
            assert!(contents.contains("error with closed stderr"));
            assert!(contents.contains("info after stderr failure"));

            drop(guard);
            logging_shutdown();
        }
    }

    #[cfg(all(feature = "simulation", madsim))]
    mod sim_tests {
        use std::sync::atomic::Ordering;

        use super::*;
        use crate::logging::{LOGGING_BYPASSED, logging_clear_bypass};

        #[rstest]
        fn test_init_under_madsim_skips_writer_thread_and_forces_bypass() {
            let config = LoggerConfig {
                bypass_logging: false,
                ..Default::default()
            };

            let temp_dir = tempdir().expect("Failed to create temporary directory");

            let file_config = FileWriterConfig {
                directory: Some(temp_dir.path().to_str().unwrap().to_string()),
                ..Default::default()
            };

            let _guard = Logger::init_with_config(
                TraderId::from("TRADER-SIM"),
                UUID4::new(),
                config,
                file_config,
            )
            .expect("init should succeed under simulation");

            assert!(LOGGING_INITIALIZED.load(Ordering::SeqCst));
            assert!(!logging_clear_bypass());
            assert!(
                LOGGING_BYPASSED.load(Ordering::SeqCst),
                "bypass must be forced under cfg(madsim) even when config disables it"
            );
            assert!(
                LOGGER_HANDLE.lock().is_none(),
                "writer thread must not be spawned under cfg(madsim)"
            );
        }
    }
}
