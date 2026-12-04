//! Routes log records through the active progress bar.
//!
//! indicatif and env_logger both write to stderr. Without coordination, a log
//! line printed while a bar is active overwrites part of the bar and leaves the
//! terminal in a messy state. The logger installed here suspends the active bar
//! around each record, so the record appears above the bar and the bar is
//! redrawn afterwards.

use std::sync::Mutex;

use indicatif::ProgressBar;
use log::{Log, Metadata, Record};

static ACTIVE_BAR: Mutex<Option<ProgressBar>> = Mutex::new(None);

/// Installs the log bridge using the same environment configuration as
/// `env_logger` and the given default filter.
pub fn init(default_filter: log::LevelFilter) {
    let logger = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or(default_filter.to_string()),
    )
    .build();
    log::set_max_level(logger.filter());
    log::set_boxed_logger(Box::new(BarAwareLogger { inner: logger }))
        .expect("failed to install logger");
}

/// Marks `bar` as the progress bar that log output must not overwrite.
pub fn set_active_bar(bar: ProgressBar) {
    *ACTIVE_BAR.lock().unwrap_or_else(|error| error.into_inner()) = Some(bar);
}

/// Clears the active progress bar before it is finished.
pub fn clear_active_bar() {
    *ACTIVE_BAR.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

fn active_bar() -> Option<ProgressBar> {
    ACTIVE_BAR
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

struct BarAwareLogger {
    inner: env_logger::Logger,
}

impl Log for BarAwareLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.inner.enabled(metadata)
    }

    fn log(&self, record: &Record<'_>) {
        if !self.inner.matches(record) {
            return;
        }
        match active_bar() {
            Some(bar) => bar.suspend(|| self.inner.log(record)),
            None => self.inner.log(record),
        }
    }

    fn flush(&self) {
        self.inner.flush();
    }
}
