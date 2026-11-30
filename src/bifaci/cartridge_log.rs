//! A cartridge's own log: what its code and the runtime under it log, carried
//! to the host on the cartridge's stderr.
//!
//! LOG frames ([`crate::bifaci::frame::Frame::log`]) belong to a request. What
//! a cartridge logs outside one — at start, in a background task, in library
//! code that knows no request, a panic — goes to its stderr, which every host
//! drains for the process's whole life. On that stream one line is either a
//! **log record** or a **raw line**:
//!
//! - A log record is one JSON object on one line whose `capdag_log` key holds
//!   its level (`error`, `warn`, `info`, `debug` or `trace`), with `target`
//!   (where in the cartridge it was logged) and `message`, both text:
//!   `{"capdag_log":"warn","target":"modelcartridge::index","message":"…"}`.
//! - Anything else is a raw line: what a native library or a stray print
//!   wrote.
//!
//! The host passes the level it listens at in [`LOG_LEVEL_ENV`] when it
//! starts the cartridge (`off`, `error`, `warn`, `info`, `debug` or
//! `trace`), and the cartridge writes records at that level and above;
//! without it, `warn`. The host logs each record at the record's level as the
//! cartridge's, and each raw line at debug. A line that names `capdag_log`
//! but is not a well-formed record is the cartridge breaking this contract,
//! and the host says so at warn, quoting the line.
//!
//! In the Rust runtime the record writer is a `tracing` subscriber that
//! [`install_cartridge_logging`] installs when the cartridge starts, so every
//! `tracing` event a cartridge (or a crate it uses) emits reaches its host.
//! The Go and Python runtimes write the same records from their own loggers.

use std::fmt::Write as _;
use std::io::Write as _;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

/// The environment variable a host starts a cartridge with: the level the
/// host listens at, and so the level the cartridge writes its records at.
pub const LOG_LEVEL_ENV: &str = "CAPDAG_CARTRIDGE_LOG";

/// The key of a log record that names its level, and marks the line a record.
pub const RECORD_KEY: &str = "capdag_log";

/// The level a cartridge writes at when its host names none.
pub const DEFAULT_LEVEL: LogLevel = LogLevel::Warn;

/// The levels of [`LOG_LEVEL_ENV`]: the record levels, and `off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Off,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Off => "off",
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
            LogLevel::Trace => "trace",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "off" => LogLevel::Off,
            "error" => LogLevel::Error,
            "warn" => LogLevel::Warn,
            "info" => LogLevel::Info,
            "debug" => LogLevel::Debug,
            "trace" => LogLevel::Trace,
            _ => return None,
        })
    }

    /// The level this process's `tracing` listens at: what a host passes the
    /// cartridges it starts, so they write what it would show and no more.
    pub fn of_this_process() -> Self {
        Self::from_filter(LevelFilter::current())
    }

    pub fn from_filter(filter: LevelFilter) -> Self {
        match filter.into_level() {
            None => LogLevel::Off,
            Some(level) => Self::from_level(level),
        }
    }

    fn from_level(level: Level) -> Self {
        match level {
            Level::ERROR => LogLevel::Error,
            Level::WARN => LogLevel::Warn,
            Level::INFO => LogLevel::Info,
            Level::DEBUG => LogLevel::Debug,
            Level::TRACE => LogLevel::Trace,
        }
    }

    fn filter(self) -> LevelFilter {
        match self {
            LogLevel::Off => LevelFilter::OFF,
            LogLevel::Error => LevelFilter::ERROR,
            LogLevel::Warn => LevelFilter::WARN,
            LogLevel::Info => LevelFilter::INFO,
            LogLevel::Debug => LevelFilter::DEBUG,
            LogLevel::Trace => LevelFilter::TRACE,
        }
    }

    /// The level named in [`LOG_LEVEL_ENV`], or [`DEFAULT_LEVEL`] when it is
    /// not set. A value that names no level is an error naming the variable.
    pub fn from_env() -> Result<Self, String> {
        match std::env::var(LOG_LEVEL_ENV) {
            Err(std::env::VarError::NotPresent) => Ok(DEFAULT_LEVEL),
            Err(std::env::VarError::NotUnicode(value)) => Err(format!(
                "{LOG_LEVEL_ENV} is not text: {value:?}; it takes off, error, warn, info, debug or trace"
            )),
            Ok(value) => Self::parse(&value).ok_or_else(|| {
                format!("{LOG_LEVEL_ENV}={value:?} names no level; it takes off, error, warn, info, debug or trace")
            }),
        }
    }
}

/// One log record of a cartridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    /// Never [`LogLevel::Off`].
    pub level: LogLevel,
    pub target: String,
    pub message: String,
}

impl LogRecord {
    /// The record as its one line, without the line's end.
    pub fn to_line(&self) -> String {
        assert_ne!(self.level, LogLevel::Off, "a log record has a level");
        serde_json::json!({
            RECORD_KEY: self.level.as_str(),
            "target": self.target,
            "message": self.message,
        })
        .to_string()
    }

    /// The record as a failure that quotes a cartridge's stderr shows it:
    /// `<level> <target>: <message>`.
    pub fn quoted(&self) -> String {
        format!("{} {}: {}", self.level.as_str(), self.target, self.message)
    }
}

/// What a line of a cartridge's stderr is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StderrLine {
    Record(LogRecord),
    /// A line that names [`RECORD_KEY`] but is no record: what is wrong.
    Malformed(String),
    Raw,
}

/// Read one line of a cartridge's stderr (without its end).
pub fn read_line(line: &str) -> StderrLine {
    let Ok(serde_json::Value::Object(object)) = serde_json::from_str::<serde_json::Value>(line) else {
        return StderrLine::Raw;
    };
    let Some(level) = object.get(RECORD_KEY) else {
        return StderrLine::Raw;
    };
    let level = match level.as_str().and_then(LogLevel::parse) {
        Some(LogLevel::Off) | None => {
            return StderrLine::Malformed(format!(
                "its {RECORD_KEY} is {level}, not one of error, warn, info, debug, trace"
            ))
        }
        Some(level) => level,
    };
    let text = |key: &str| match object.get(key) {
        Some(serde_json::Value::String(text)) => Ok(text.clone()),
        Some(other) => Err(format!("its {key} is {other}, not text")),
        None => Err(format!("it has no {key}")),
    };
    let target = match text("target") {
        Ok(target) => target,
        Err(what) => return StderrLine::Malformed(what),
    };
    let message = match text("message") {
        Ok(message) => message,
        Err(what) => return StderrLine::Malformed(what),
    };
    if let Some(extra) = object.keys().find(|key| !matches!(key.as_str(), RECORD_KEY | "target" | "message")) {
        return StderrLine::Malformed(format!("it has a key {extra:?} a record does not have"));
    }
    StderrLine::Record(LogRecord { level, target, message })
}

/// Log a record a cartridge wrote, at its level, as the cartridge's: the
/// event's target is `cartridge`, its `cartridge` field names which, and its
/// `origin` field is where in the cartridge it was logged.
pub fn emit_record(cartridge: &str, record: &LogRecord) {
    let origin = record.target.as_str();
    let message = record.message.as_str();
    match record.level {
        LogLevel::Error => tracing::error!(target: "cartridge", cartridge, origin, "{message}"),
        LogLevel::Warn => tracing::warn!(target: "cartridge", cartridge, origin, "{message}"),
        LogLevel::Info => tracing::info!(target: "cartridge", cartridge, origin, "{message}"),
        LogLevel::Debug => tracing::debug!(target: "cartridge", cartridge, origin, "{message}"),
        LogLevel::Trace => tracing::trace!(target: "cartridge", cartridge, origin, "{message}"),
        LogLevel::Off => unreachable!("a log record has a level"),
    }
}

/// Log one line of a cartridge's stderr as the host does, and return the
/// line as the cartridge's death report quotes it: a record as
/// `<level> <target>: <message>`, anything else as it is.
pub fn forward_line(cartridge: &str, line: &str) -> String {
    match read_line(line) {
        StderrLine::Record(record) => {
            emit_record(cartridge, &record);
            record.quoted()
        }
        StderrLine::Malformed(what) => {
            tracing::warn!(
                target: "cartridge",
                cartridge,
                "the cartridge wrote a log record that is not well formed ({what}): {line}"
            );
            line.to_string()
        }
        StderrLine::Raw => {
            tracing::debug!(target: "cartridge", cartridge, "[cartridge stderr] {line}");
            line.to_string()
        }
    }
}

/// How a cartridge's events are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogMode {
    /// Under a host: one record per line on stderr.
    Records,
    /// Run from a command line: one line a person reads, `[warn] message`.
    Lines,
}

/// Install the `tracing` subscriber that writes this cartridge's events to
/// stderr at `level`, and a panic hook that logs a panic as an error event,
/// with its backtrace when one is captured. Once per process: a process that
/// already has a global subscriber (one the cartridge installed itself)
/// is refused, saying so, since its events would not reach the host.
pub fn install_cartridge_logging(mode: LogMode, level: LogLevel) -> Result<(), String> {
    tracing_subscriber::registry()
        .with(RecordWriter { mode, sink: Box::new(Stderr) }.with_filter(level.filter()))
        .try_init()
        .map_err(|error| {
            format!(
                "the cartridge's log could not be installed: {error}. The cartridge runtime installs the \
                 process's tracing subscriber itself; a cartridge does not install its own"
            )
        })?;
    std::panic::set_hook(Box::new(|info| {
        let backtrace = std::backtrace::Backtrace::capture();
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("<unnamed>");
        match backtrace.status() {
            std::backtrace::BacktraceStatus::Captured => {
                tracing::error!(target: "panic", "thread '{thread}' {info}\n{backtrace}")
            }
            _ => tracing::error!(target: "panic", "thread '{thread}' {info}"),
        }
    }));
    Ok(())
}

/// Where a cartridge's lines are written: stderr, or a test's own.
trait RecordSink: Send + Sync + 'static {
    fn write_line(&self, line: &str);
}

struct Stderr;

impl RecordSink for Stderr {
    fn write_line(&self, line: &str) {
        // One write of the whole line, so lines from threads never interleave.
        let _ = std::io::stderr().lock().write_all(format!("{line}\n").as_bytes());
    }
}

/// The layer that writes each event, as a record or a line.
struct RecordWriter {
    mode: LogMode,
    sink: Box<dyn RecordSink>,
}

impl<S: Subscriber> Layer<S> for RecordWriter {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = EventText::default();
        event.record(&mut fields);
        let level = LogLevel::from_level(*event.metadata().level());
        let target = fields.log_target.take().unwrap_or_else(|| event.metadata().target().to_string());
        let message = fields.text();
        let line = match self.mode {
            LogMode::Records => LogRecord { level, target, message }.to_line(),
            LogMode::Lines => format!("[{}] {message}", level.as_str()),
        };
        self.sink.write_line(&line);
    }
}

/// An event's message, then its other fields as ` key=value`. An event that
/// came from the `log` crate names its own target in `log.target`; its other
/// `log.` fields are where it was logged and are left out.
#[derive(Default)]
struct EventText {
    message: String,
    rest: String,
    log_target: Option<String>,
}

impl EventText {
    fn text(&self) -> String {
        format!("{}{}", self.message, self.rest)
    }
}

impl Visit for EventText {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message.push_str(value),
            "log.target" => self.log_target = Some(value.to_string()),
            name if name.starts_with("log.") => {}
            name => {
                let _ = write!(self.rest, " {name}={value}");
            }
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => {
                let _ = write!(self.message, "{value:?}");
            }
            "log.target" => self.log_target = Some(format!("{value:?}")),
            name if name.starts_with("log.") => {}
            name => {
                let _ = write!(self.rest, " {name}={value:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST7280: a record is one line whose capdag_log key is its level, and
    // reads back as the same record.
    #[test]
    fn test7280_record_round_trips_through_its_line() {
        let record = LogRecord {
            level: LogLevel::Warn,
            target: "modelcartridge::index".into(),
            message: "the local copy of \"a\" is removed: its hash does not match\nsecond line".into(),
        };
        let line = record.to_line();
        assert!(!line.contains('\n'), "a record is one line: {line}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap()[RECORD_KEY],
            "warn"
        );
        assert_eq!(read_line(&line), StderrLine::Record(record));
    }

    // TEST7281: what is not a record is a raw line, and a line that names
    // capdag_log but breaks the record's shape is malformed, saying how.
    #[test]
    fn test7281_raw_and_malformed_lines() {
        assert_eq!(read_line("thread 'main' panicked at src/main.rs:3:5"), StderrLine::Raw);
        assert_eq!(read_line("{\"level\":\"warn\",\"message\":\"x\"}"), StderrLine::Raw);
        assert_eq!(read_line("[1, 2]"), StderrLine::Raw);
        let malformed = |line: &str| match read_line(line) {
            StderrLine::Malformed(what) => what,
            other => panic!("{line} read as {other:?}"),
        };
        assert!(malformed(r#"{"capdag_log":"loud","target":"t","message":"m"}"#).contains("loud"));
        assert!(malformed(r#"{"capdag_log":"off","target":"t","message":"m"}"#).contains("off"));
        assert!(malformed(r#"{"capdag_log":"warn","message":"m"}"#).contains("target"));
        assert!(malformed(r#"{"capdag_log":"warn","target":"t","message":3}"#).contains("message"));
        assert!(malformed(r#"{"capdag_log":"warn","target":"t","message":"m","at":1}"#).contains("\"at\""));
    }

    /// Every event logged while `body` runs, as (level, target, cartridge
    /// field, message).
    fn logged(body: impl FnOnce()) -> Vec<(Level, String, Option<String>, String)> {
        #[derive(Default)]
        struct Fields {
            cartridge: Option<String>,
            message: String,
        }
        impl Visit for Fields {
            fn record_str(&mut self, field: &Field, value: &str) {
                match field.name() {
                    "cartridge" => self.cartridge = Some(value.to_string()),
                    "message" => self.message = value.to_string(),
                    _ => {}
                }
            }
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.message = format!("{value:?}");
                }
            }
        }
        struct Collect(std::sync::Arc<std::sync::Mutex<Vec<(Level, String, Option<String>, String)>>>);
        impl<S: Subscriber> Layer<S> for Collect {
            fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
                let mut fields = Fields::default();
                event.record(&mut fields);
                self.0.lock().unwrap().push((
                    *event.metadata().level(),
                    event.metadata().target().to_string(),
                    fields.cartridge,
                    fields.message,
                ));
            }
        }
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Collect(events.clone()));
        tracing::subscriber::with_default(subscriber, body);
        let events = events.lock().unwrap().clone();
        events
    }

    // TEST7283: a host logs each record a cartridge writes at the record's
    // level as that cartridge's, a raw line at debug, and a malformed record
    // at warn quoting it; what it keeps for a death report is the record
    // rendered and the other lines as they are.
    #[test]
    fn test7283_host_forwards_each_line_at_its_level() {
        let record = LogRecord { level: LogLevel::Warn, target: "fixture::index".into(), message: "the copy is removed".into() }.to_line();
        let mut quoted = Vec::new();
        let events = logged(|| {
            quoted.push(forward_line("fixture", &record));
            quoted.push(forward_line("fixture", "thread 'main' panicked"));
            quoted.push(forward_line("fixture", r#"{"capdag_log":"loud","target":"t","message":"m"}"#));
        });
        assert_eq!(
            quoted,
            vec![
                "warn fixture::index: the copy is removed".to_string(),
                "thread 'main' panicked".to_string(),
                r#"{"capdag_log":"loud","target":"t","message":"m"}"#.to_string(),
            ]
        );
        assert_eq!(events.len(), 3, "{events:?}");
        assert_eq!(events[0], (Level::WARN, "cartridge".into(), Some("fixture".into()), "the copy is removed".into()));
        assert_eq!((events[1].0, events[1].2.as_deref()), (Level::DEBUG, Some("fixture")));
        assert!(events[1].3.contains("thread 'main' panicked"), "{events:?}");
        assert_eq!((events[2].0, events[2].2.as_deref()), (Level::WARN, Some("fixture")));
        assert!(events[2].3.contains("not well formed") && events[2].3.contains("loud"), "{events:?}");
    }

    // TEST7284: a cartridge's events are written as records at the level it
    // was started with, and nothing below it.
    #[test]
    fn test7284_records_are_written_at_the_level_given() {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
        impl RecordSink for Sink {
            fn write_line(&self, line: &str) {
                self.0.lock().unwrap().push(line.to_string());
            }
        }
        let layer = RecordWriter { mode: LogMode::Records, sink: Box::new(Sink(lines.clone())) }.with_filter(LogLevel::Info.filter());
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::warn!(target: "fixture::index", path = "/m", "the copy is removed");
            tracing::info!(target: "fixture", "fetched");
            tracing::debug!(target: "fixture", "not written");
        });
        let read: Vec<StderrLine> = lines.lock().unwrap().iter().map(|line| read_line(line)).collect();
        assert_eq!(
            read,
            vec![
                StderrLine::Record(LogRecord { level: LogLevel::Warn, target: "fixture::index".into(), message: "the copy is removed path=/m".into() }),
                StderrLine::Record(LogRecord { level: LogLevel::Info, target: "fixture".into(), message: "fetched".into() }),
            ]
        );
    }

    // TEST7282: the level variable takes the six level words and nothing else.
    #[test]
    fn test7282_level_words() {
        for level in [LogLevel::Off, LogLevel::Error, LogLevel::Warn, LogLevel::Info, LogLevel::Debug, LogLevel::Trace] {
            assert_eq!(LogLevel::parse(level.as_str()), Some(level));
        }
        assert_eq!(LogLevel::parse("WARN"), None);
        assert_eq!(LogLevel::parse("warning"), None);
        assert_eq!(LogLevel::from_filter(LevelFilter::OFF), LogLevel::Off);
        assert_eq!(LogLevel::from_filter(LevelFilter::INFO), LogLevel::Info);
    }
}
