//! qgreetd: the supervisor. Specification: docs/ARCHITECTURE.md section 6.
#![forbid(unsafe_code)]

mod cli;
mod engine;
mod ipc;
mod logging;
mod notify;
mod supervise;

fn main() {
    let args = cli::Args::parse(std::env::args().skip(1));
    let code = supervise::run(args);
    std::process::exit(code);
}
