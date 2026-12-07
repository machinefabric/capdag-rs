//! A cartridge's own log: what its code, and the crates it uses, log with
//! `tracing` while it handles a request, carried to the host as that
//! request's LOG frames.
//!
//! A cartridge writes nothing on stderr and installs no subscriber of its
//! own: what anyone sees of a cartridge is the frames it sends
//! ([docs 13.4](../../../docs/13.4-progress-and-logging.md)). The runtime
//! runs each handler inside a request span, and the subscriber it installs
//! turns every event under that span, the tasks the handler starts with the
//! span included, into a LOG frame on that request: the event's level as
//! the frame's level, its message (then its other fields as ` key=value`)
//! as the frame's message, and `internal` as its attribution class, since an
//! event is the cartridge reporting on its own working. A handler that
//! means another class, or one argument, says so through
//! [`OutputStream::log`](super::cartridge_runtime::OutputStream::log) and
//! [`OutputStream::log_for_argument`](super::cartridge_runtime::OutputStream::log_for_argument),
//! which take the class typed. An event under no request span goes nowhere.
//!
//! The host passes the level it listens at in [`LOG_LEVEL_ENV`] when it
//! starts the cartridge (`off`, `error`, `warn`, `info`, `debug` or
//! `trace`); events at that level and above are sent, and without the
//! variable, those at `warn` and above. A value that names no level stops
//! the cartridge before its handshake.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use tracing::field::{Field, Visit};
use tracing::instrument::Instrument;
use tracing::span::{Attributes, Id};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, Filter, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

use super::cartridge_runtime::ProgressSender;
use crate::failure::AttributionClass;

/// The environment variable a host starts a cartridge with: the level the
/// host listens at, and so the level the cartridge sends its events at.
pub const LOG_LEVEL_ENV: &str = "CAPDAG_CARTRIDGE_LOG";

/// The level a cartridge sends at when its host names none.
pub const DEFAULT_LEVEL: LogLevel = LogLevel::Warn;

/// The target of the span a handler runs in.
const REQUEST_SPAN_TARGET: &str = "capdag::request";

/// The levels of [`LOG_LEVEL_ENV`].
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
    /// cartridges it starts, so they send what it would show and no more.
    /// Always one of the variable's words, so a host never starts a
    /// cartridge with a level it would refuse.
    pub fn of_this_process() -> Self {
        Self::from_filter(LevelFilter::current())
    }

    pub fn from_filter(filter: LevelFilter) -> Self {
        match filter.into_level() {
            None => LogLevel::Off,
            Some(Level::ERROR) => LogLevel::Error,
            Some(Level::WARN) => LogLevel::Warn,
            Some(Level::INFO) => LogLevel::Info,
            Some(Level::DEBUG) => LogLevel::Debug,
            Some(Level::TRACE) => LogLevel::Trace,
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

/// The level word a LOG frame of an event at `level` carries.
fn frame_level(level: Level) -> &'static str {
    match level {
        Level::ERROR => "error",
        Level::WARN => "warn",
        Level::INFO => "info",
        Level::DEBUG => "debug",
        Level::TRACE => "trace",
    }
}

/// Where the events of each request being handled go, by the key its span
/// carries.
static REQUESTS: LazyLock<Mutex<HashMap<u64, ProgressSender>>> = LazyLock::new(Default::default);
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

fn requests() -> std::sync::MutexGuard<'static, HashMap<u64, ProgressSender>> {
    REQUESTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A request's key in [`REQUESTS`], taken out when the request's work ends.
struct Handling(u64);

impl Drop for Handling {
    fn drop(&mut self) {
        requests().remove(&self.0);
    }
}

/// Run `work` as the handling of the request `logs` sends LOG frames on:
/// every event under it becomes one of that request's LOG frames.
pub(crate) async fn in_request<F: Future>(logs: ProgressSender, work: F) -> F::Output {
    let key = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    requests().insert(key, logs);
    let _handling = Handling(key);
    work.instrument(tracing::span!(target: REQUEST_SPAN_TARGET, Level::ERROR, "request", capdag_request = key))
        .await
}

/// Install the subscriber that sends this cartridge's events, at `level` and
/// above, as the LOG frames of the requests they are under. Once per
/// process: a process that already has a global subscriber (one the
/// cartridge installed itself) is refused, saying so, since its events would
/// reach no one.
pub fn install_cartridge_logging(level: LogLevel) -> Result<(), String> {
    tracing_subscriber::registry()
        .with(LogFrames.with_filter(SentAt(level.filter())))
        .try_init()
        .map_err(|error| {
            format!(
                "the cartridge's log could not be installed: {error}. The cartridge runtime installs the \
                 process's tracing subscriber itself; a cartridge does not install its own"
            )
        })
}

/// What the cartridge's subscriber sees: events at the level sent, and the
/// spans they may be under.
struct SentAt(LevelFilter);

impl<S> Filter<S> for SentAt {
    fn enabled(&self, meta: &Metadata<'_>, _: &Context<'_, S>) -> bool {
        if meta.is_span() {
            meta.target() == REQUEST_SPAN_TARGET || *meta.level() <= self.0
        } else {
            *meta.level() <= self.0
        }
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        // The request span is at error, so it is seen at every level but off.
        Some(self.0)
    }
}

/// The key of the request a span is the handling of.
struct RequestKey(u64);

thread_local! {
    /// Whether this thread is sending a LOG frame of an event.
    static SENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The layer that sends each event under a request span as its LOG frame.
struct LogFrames;

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for LogFrames {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if attrs.metadata().target() != REQUEST_SPAN_TARGET {
            return;
        }
        let mut key = KeyField(None);
        attrs.record(&mut key);
        if let (Some(key), Some(span)) = (key.0, ctx.span(id)) {
            span.extensions_mut().insert(RequestKey(key));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let Some(key) = ctx
            .event_scope(event)
            .and_then(|mut scope| scope.find_map(|span| span.extensions().get::<RequestKey>().map(|key| key.0)))
        else {
            return; // Under no request: it goes nowhere.
        };
        let Some(logs) = requests().get(&key).cloned() else {
            return; // Its request's handling has ended.
        };
        let mut text = EventText::default();
        event.record(&mut text);
        let message = text.text();
        if message.trim().is_empty() {
            return; // A LOG frame says something.
        }
        // An event made while this thread sends a LOG frame (by whatever the
        // sending does) is not sent in turn: sending a frame never makes one.
        if SENDING.with(|sending| sending.replace(true)) {
            return;
        }
        logs.log(frame_level(*event.metadata().level()), AttributionClass::Internal, &message);
        SENDING.with(|sending| sending.set(false));
    }
}

/// The request key a request span is created with.
struct KeyField(Option<u64>);

impl Visit for KeyField {
    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "capdag_request" {
            self.0 = Some(value);
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

/// An event's message, then its other fields as ` key=value`. An event that
/// came from the `log` crate carries where it was logged in `log.` fields,
/// which are left out.
#[derive(Default)]
struct EventText {
    message: String,
    rest: String,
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
    use crate::bifaci::cartridge_runtime::FrameSender;
    use crate::bifaci::frame::{Frame, FrameType, MessageId};
    use std::sync::Arc;

    /// A request's LOG frames, as sent.
    #[derive(Default)]
    struct Sent(Mutex<Vec<Frame>>);

    impl FrameSender for Sent {
        fn send(&self, frame: &Frame) -> Result<(), crate::bifaci::cartridge_runtime::RuntimeError> {
            self.0.lock().unwrap().push(frame.clone());
            Ok(())
        }
    }

    impl Sent {
        fn logs(&self) -> Vec<(String, String, String)> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|frame| frame.frame_type == FrameType::Log)
                .map(|frame| {
                    (
                        frame.log_level().unwrap().to_string(),
                        frame.attribution_class().unwrap().as_str().to_string(),
                        frame.log_message().unwrap().to_string(),
                    )
                })
                .collect()
        }
    }

    /// The cartridge's subscriber at `level`, for this thread only.
    fn subscriber(level: LogLevel) -> impl Subscriber + Send + Sync {
        tracing_subscriber::registry().with(LogFrames.with_filter(SentAt(level.filter())))
    }

    fn request(id: u64) -> (Arc<Sent>, ProgressSender) {
        let sent = Arc::new(Sent::default());
        let logs = ProgressSender::for_request(sent.clone(), MessageId::Uint(id), None);
        (sent, logs)
    }

    // TEST7291: an event logged while a request is handled is a LOG frame on
    // that request: its level, its message and other fields, and the
    // internal class; events below the level the host asked for are not sent.
    #[tokio::test]
    async fn test7291_an_event_in_a_request_is_its_log_frame() {
        let _subscriber = tracing::subscriber::set_default(subscriber(LogLevel::Info));
        let (sent, logs) = request(7);
        in_request(logs, async {
            tracing::warn!(path = "/m", "the copy is removed");
            tracing::info!("fetched");
            tracing::debug!("not sent");
        })
        .await;
        assert_eq!(
            sent.logs(),
            vec![
                ("warn".into(), "internal".into(), "the copy is removed path=/m".into()),
                ("info".into(), "internal".into(), "fetched".into()),
            ]
        );
        let frames = sent.0.lock().unwrap();
        assert!(frames.iter().all(|frame| frame.id == MessageId::Uint(7)), "each is the request's own");
    }

    // TEST7287: an event under no request goes nowhere, and each request's
    // events go to that request alone.
    #[tokio::test]
    async fn test7287_an_event_outside_a_request_goes_nowhere() {
        let _subscriber = tracing::subscriber::set_default(subscriber(LogLevel::Warn));
        let (first, first_logs) = request(1);
        let (second, second_logs) = request(2);
        tracing::warn!("before any request");
        in_request(first_logs, async { tracing::warn!("first") }).await;
        in_request(second_logs, async { tracing::warn!("second") }).await;
        tracing::warn!("after them");
        assert_eq!(first.logs(), vec![("warn".into(), "internal".into(), "first".into())]);
        assert_eq!(second.logs(), vec![("warn".into(), "internal".into(), "second".into())]);
    }

    // TEST7288: the level variable takes the six level words and nothing
    // else, and a host names its own level as one of them.
    #[test]
    fn test7288_level_words() {
        for word in ["off", "error", "warn", "info", "debug", "trace"] {
            assert_eq!(LogLevel::parse(word).map(LogLevel::as_str), Some(word));
        }
        for wrong in ["WARN", "warning", ""] {
            assert_eq!(LogLevel::parse(wrong), None, "{wrong:?} is refused");
        }
        for filter in [LevelFilter::OFF, LevelFilter::ERROR, LevelFilter::WARN, LevelFilter::INFO, LevelFilter::DEBUG, LevelFilter::TRACE] {
            let named = LogLevel::from_filter(filter);
            assert_eq!(LogLevel::parse(named.as_str()), Some(named));
        }
    }

    // TEST7289: a task the handler starts carrying its request's span logs
    // to that request.
    #[tokio::test]
    async fn test7289_a_task_carrying_the_span_logs_to_its_request() {
        let _subscriber = tracing::subscriber::set_default(subscriber(LogLevel::Warn));
        let (sent, logs) = request(3);
        in_request(logs, async {
            tokio::spawn(async { tracing::warn!("from the task") }.in_current_span())
                .await
                .unwrap();
        })
        .await;
        assert_eq!(sent.logs(), vec![("warn".into(), "internal".into(), "from the task".into())]);
    }

    // TEST8091: blocking work a handler runs with run_with_keepalive, on a
    // thread of its own, logs to the handler's request, between what the
    // handler logs before and after it, and each event is sent once.
    #[tokio::test]
    async fn test8091_work_run_with_keepalive_logs_to_its_request() {
        use crate::bifaci::cartridge_runtime::OutputStream;
        use crate::bifaci::frame::DEFAULT_MAX_CHUNK;
        let _subscriber = tracing::subscriber::set_default(subscriber(LogLevel::Warn));
        let (sent, logs) = request(9);
        let output = OutputStream::new(
            sent.clone(),
            "stream-1".to_string(),
            "media:test".to_string(),
            MessageId::Uint(9),
            None,
            DEFAULT_MAX_CHUNK,
        );
        let answer = in_request(logs, async {
            tracing::warn!("loading");
            let answer = output
                .run_with_keepalive(0.25, "Loading model", || {
                    tracing::warn!("computes on the CPU");
                    42
                })
                .await
                .unwrap();
            tracing::warn!("loaded");
            answer
        })
        .await;
        assert_eq!(answer, 42);
        tracing::warn!("after the request");
        // The keepalive's own frames are left out: its progress ticks and its
        // lifecycle messages, which the runtime sends whatever level the host
        // listens at.
        let said: Vec<(MessageId, String, String)> = sent
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|frame| {
                frame.frame_type == FrameType::Log
                    && frame.log_level() != Some("progress")
                    && !frame.log_message().unwrap_or("").starts_with("[keepalive]")
            })
            .map(|frame| {
                (frame.id.clone(), frame.log_level().unwrap().to_string(), frame.log_message().unwrap().to_string())
            })
            .collect();
        let on_request = |message: &str| (MessageId::Uint(9), "warn".to_string(), message.to_string());
        assert_eq!(said, vec![on_request("loading"), on_request("computes on the CPU"), on_request("loaded")]);
    }
}
