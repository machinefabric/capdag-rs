//! What a test's own thread logs, collected, for a test to say what was
//! logged and at which level.
//!
//! The collector is the thread's default subscriber while its guard lives. A
//! `#[tokio::test]` runtime runs every task on the test's thread, so what the
//! tasks a test starts log is collected too; a task on another thread's
//! runtime is not.

use std::sync::{Arc, Mutex};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;

/// Each event logged, in order: its level and its message.
pub(crate) type Logged = Arc<Mutex<Vec<(tracing::Level, String)>>>;

/// Collect what this thread logs, at every level, until the guard is dropped.
pub(crate) fn collect() -> (tracing::subscriber::DefaultGuard, Logged) {
    struct Collect(Logged);
    impl<S: tracing::Subscriber> Layer<S> for Collect {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            struct Message(String);
            impl tracing::field::Visit for Message {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    if field.name() == "message" {
                        self.0 = format!("{value:?}");
                    }
                }
            }
            let mut message = Message(String::new());
            event.record(&mut message);
            self.0.lock().unwrap().push((*event.metadata().level(), message.0));
        }
    }
    let logged: Logged = Arc::new(Mutex::new(Vec::new()));
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(Collect(Arc::clone(&logged))));
    (guard, logged)
}
