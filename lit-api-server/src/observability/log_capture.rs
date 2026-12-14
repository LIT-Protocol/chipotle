//! Test-only tracing capture: collects every span attribute and event field the
//! code under test emits, at every level, so a test can assert that a secret
//! never reaches logs or telemetry.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::DefaultGuard;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt as _};
use tracing_subscriber::{Layer, Registry};

#[derive(Clone, Default)]
pub(crate) struct CapturedLogs(Arc<Mutex<String>>);

impl CapturedLogs {
    /// Capture everything emitted on the current thread until the guard drops.
    pub(crate) fn start() -> (Self, DefaultGuard) {
        let logs = Self::default();
        let guard = tracing::subscriber::set_default(Registry::default().with(logs.clone()));
        (logs, guard)
    }

    pub(crate) fn text(&self) -> String {
        self.0.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

impl Visit for CapturedLogs {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if let Ok(mut out) = self.0.lock() {
            let _ = writeln!(out, "{}={value:?}", field.name());
        }
    }
}

impl<S: Subscriber> Layer<S> for CapturedLogs {
    fn on_new_span(&self, attrs: &Attributes<'_>, _id: &Id, _ctx: Context<'_, S>) {
        if let Ok(mut out) = self.0.lock() {
            let _ = writeln!(out, "span {}", attrs.metadata().name());
        }
        attrs.record(&mut self.clone());
    }

    fn on_record(&self, _id: &Id, values: &Record<'_>, _ctx: Context<'_, S>) {
        values.record(&mut self.clone());
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        event.record(&mut self.clone());
    }
}
