//! Logging setup. The renderer always logs to stderr (the supervisor inherits
//! it, so the lines land in the journal). Logging must never be a reason for the
//! greeter to fail: initialisation errors are ignored.

use tracing_subscriber::EnvFilter;

/// Install the process-wide subscriber. `RUST_LOG` wins over `config_level`.
pub fn init(config_level: &str) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("info,qgreet_render={config_level}")));
    let _init_result = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

/// Turn a panic into one error log line before it unwinds into `catch_unwind`.
/// The hook itself must not allocate unboundedly or panic.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|location| format!("{}:{}", location.file(), location.line()))
            .unwrap_or_else(|| "unknown".to_string());
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .map(|text| (*text).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".to_string());
        tracing::error!(location = %location, payload = %payload, "renderer panicked");
    }));
}
