//! qgreet-render: the greeter renderer. Specification:
//! `docs/ARCHITECTURE.md` section 5, protocol in `docs/PROTOCOL.md`.
//!
//! Only this crate may use `unsafe` (EGL/GL/libwayland FFI), each block with a
//! `// SAFETY:` comment. Every frame and IPC/Wayland handler runs inside
//! `catch_unwind`, so a panic is an error log plus a non-zero exit, never a
//! hang.

mod audio;
mod cli;
mod faults;
mod frame_stats;
mod gl;
mod ipc;
mod locale;
mod logging;
mod startup;
mod ui;
mod video;
mod wl;

use std::panic::AssertUnwindSafe;
use std::time::Instant;

fn main() {
    // The clock starts before anything else so the first-frame log measures the
    // whole renderer start, not just the event loop.
    let start = Instant::now();
    startup::init();
    // libmpv requires LC_NUMERIC=C. `setlocale` is process-global and not
    // thread-safe, so this runs before `wl::run` spawns any thread or libmpv is
    // created; a failure only degrades video, so it is logged and we carry on.
    let locale_error = locale::ensure_numeric_locale().err();
    logging::install_panic_hook();
    logging::init("info");
    startup::mark("renderer entry");
    if let Some(error) = locale_error {
        tracing::warn!(%error, "cannot set LC_NUMERIC=C; libmpv may fail to initialise");
    }

    let args = cli::Args::parse(std::env::args().skip(1));
    let code = match std::panic::catch_unwind(AssertUnwindSafe(|| wl::run(args, start))) {
        Ok(code) => code,
        Err(_) => {
            tracing::error!("renderer panicked outside a handler; exiting non-zero");
            70
        }
    };
    std::process::exit(code);
}
