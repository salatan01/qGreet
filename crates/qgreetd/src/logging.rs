//! Logging setup: journald when the unit provides it, stderr otherwise.
//! Logging must never be a reason for the greeter to fail, so every init error
//! falls back to the next option and is otherwise ignored.

use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Install the process-wide subscriber. `RUST_LOG` overrides `config_level`.
pub fn init(config_level: &str) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("info,qgreetd={config_level}")));

    if std::env::var_os("JOURNAL_STREAM").is_some()
        && let Ok(journald) = tracing_journald::layer()
        && tracing_subscriber::registry()
            .with(filter.clone())
            .with(journald)
            .try_init()
            .is_ok()
    {
        return;
    }

    let _init_result = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
