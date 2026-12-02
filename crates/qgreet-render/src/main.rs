//! qgreet-render: the greeter renderer. Specification:
//! `docs/ARCHITECTURE.md` section 5, protocol in `docs/PROTOCOL.md`.
//!
//! Only this crate may use `unsafe` (EGL/GL/libwayland FFI), each block with a
//! `// SAFETY:` comment. Every frame and IPC/Wayland handler runs inside
//! `catch_unwind`, so a panic is an error log plus a non-zero exit, never a
//! hang.

mod cli;
mod faults;
mod gl;
mod ipc;
mod logging;
mod wl;

use std::panic::AssertUnwindSafe;
use std::time::Instant;

fn main() {
    // The clock starts before anything else so the first-frame log measures the
    // whole renderer start, not just the event loop.
    let start = Instant::now();
    logging::install_panic_hook();
    logging::init("info");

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
