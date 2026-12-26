use std::env::{self, VarError};

use tracing_subscriber::EnvFilter;

use crate::settings::{LOG, Setting};

/// Write JSON log lines to standard error, filtered by `GITHUB_COLLECTOR_LOG`.
///
/// An invalid filter leaves logging on the default filter, so that the caller can report it.
pub fn init_logging() -> Result<(), String> {
    let (filter, result) = match filter() {
        Ok(filter) => (filter, Ok(())),
        Err(message) => (EnvFilter::new(LOG.default), Err(message)),
    };
    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_current_span(true)
        .with_span_list(false)
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    result
}

fn filter() -> Result<EnvFilter, String> {
    let Setting { name, default } = LOG;
    let invalid = || format!("{name} must be a tracing filter directive such as {default}");
    let value = match env::var(name) {
        Ok(value) if !value.trim().is_empty() => value,
        Ok(_) | Err(VarError::NotPresent) => default.to_owned(),
        Err(VarError::NotUnicode(_)) => return Err(invalid()),
    };
    EnvFilter::builder().parse(value).map_err(|_| invalid())
}
