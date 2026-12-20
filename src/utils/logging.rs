//! Tracing setup with a bounded in-memory UI log and optional rolling files.

use std::fmt;
use std::sync::{Arc, OnceLock};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::fmt::time::ChronoLocal;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

use crate::core::config::{AppPaths, LoggingConfig};
use crate::core::state::{SharedState, UiLogLine};
use crate::utils::time::now_ms;

/// Severity shown in the GUI and written to file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn from_tracing(level: &Level) -> Self {
        match *level {
            Level::TRACE => Self::Trace,
            Level::DEBUG => Self::Debug,
            Level::INFO => Self::Info,
            Level::WARN => Self::Warn,
            Level::ERROR => Self::Error,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "trace" => Self::Trace,
            "debug" => Self::Debug,
            "warn" | "warning" => Self::Warn,
            "error" => Self::Error,
            _ => Self::Info,
        }
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A complete log line retained in memory.
#[derive(Debug, Clone)]
pub struct LogRecord {
    pub timestamp_ms: i64,
    pub level: LogLevel,
    pub target: String,
    pub message: String,
}

impl From<LogRecord> for UiLogLine {
    fn from(value: LogRecord) -> Self {
        Self {
            timestamp_ms: value.timestamp_ms,
            level: value.level,
            target: value.target,
            message: value.message,
        }
    }
}

/// Keeps the non-blocking file writer alive for the process lifetime.
pub struct LoggingGuard {
    _file_guard: Option<WorkerGuard>,
}

static RELOAD_FILTER: OnceLock<Box<dyn Fn(&str) + Send + Sync>> = OnceLock::new();

struct FieldCollector {
    message: Option<String>,
    fields: Vec<String>,
}

impl Visit for FieldCollector {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else if !value.is_empty() {
            self.fields.push(format!("{}={}", field.name(), value));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let rendered = format!("{value:?}");
        if field.name() == "message" {
            if self.message.is_none() {
                self.message = Some(rendered);
            }
        } else if !rendered.is_empty() {
            self.fields.push(format!("{}={}", field.name(), rendered));
        }
    }
}

struct UiLogLayer {
    shared: Arc<SharedState>,
}

impl<S: Subscriber> Layer<S> for UiLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        let metadata = event.metadata();
        let mut collector = FieldCollector {
            message: None,
            fields: Vec::new(),
        };
        event.record(&mut collector);
        let mut message = collector.message.unwrap_or_else(|| metadata.name().to_string());
        if !collector.fields.is_empty() {
            message.push_str("  ");
            message.push_str(&collector.fields.join(" "));
        }
        let record = LogRecord {
            timestamp_ms: now_ms(),
            level: LogLevel::from_tracing(metadata.level()),
            target: metadata.target().to_string(),
            message,
        };
        self.shared.push_log(record.into());
    }
}

fn filter_directives(level: &str) -> String {
    let level = match level.to_ascii_lowercase().as_str() {
        "trace" | "debug" | "info" | "warn" | "error" => level.to_ascii_lowercase(),
        _ => "info".to_string(),
    };
    format!(
        "{level},hyper=warn,hyper_util=warn,reqwest=warn,rustls=warn,notify=warn,eframe=warn,egui=warn,winit=warn,tungstenite=warn"
    )
}

/// Install the global tracing subscriber.
///
/// Must be called once, after the shared state exists. Returns a guard that
/// must stay alive (it owns the file writer thread).
pub fn init(shared: Arc<SharedState>, paths: &AppPaths, config: &LoggingConfig) -> LoggingGuard {
    let _ = std::fs::create_dir_all(&paths.log_dir);
    let filter = EnvFilter::try_new(filter_directives(&config.level))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let (filter_layer, reload_handle) = reload::Layer::new(filter);

    let reload_fn = move |level: &str| {
        let directives = filter_directives(level);
        let _ = reload_handle.modify(|filter| {
            if let Ok(new_filter) = EnvFilter::try_new(&directives) {
                *filter = new_filter;
            }
        });
    };
    let _ = RELOAD_FILTER.set(Box::new(reload_fn));

    let mut guard = None;
    let file_layer = if config.file_enabled {
        let appender = tracing_appender::rolling::Builder::new()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("dlna-luna")
            .filename_suffix("log")
            .max_log_files(14)
            .build(&paths.log_dir)
            .ok();
        appender.map(|file| {
            let (writer, worker_guard) = tracing_appender::non_blocking(file);
            guard = Some(worker_guard);
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_ansi(false)
                .with_target(true)
                .with_level(true)
                .with_timer(ChronoLocal::rfc_3339())
        })
    } else {
        None
    };

    let ui_layer = UiLogLayer { shared };

    tracing_subscriber::registry()
        .with(filter_layer)
        .with(file_layer)
        .with(ui_layer)
        .init();

    LoggingGuard {
        _file_guard: guard,
    }
}

/// Change the global log filter at runtime.
pub fn set_level(level: &str) {
    if let Some(reload) = RELOAD_FILTER.get() {
        reload(level);
    }
}

/// Convenience macro target for service logs.
pub const TARGET: &str = "dlna_luna";
