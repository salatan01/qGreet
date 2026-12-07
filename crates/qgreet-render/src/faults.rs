//! Fault injection for the renderer skeleton (`docs/ARCHITECTURE.md` section 9).
//!
//! Only compiled in with `--features fault-injection`; the packaged build has
//! no way to arm a fault. Every fault is a real process failure the supervisor
//! must survive per the failure matrix.

#[cfg(feature = "fault-injection")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Exit with a non-zero code after roughly this long.
    CrashAfterSeconds(u64),
    /// Stop servicing the event loop (no heartbeats) forever.
    Hang,
    /// Abort the process (SIGABRT), the failure-matrix "segfaults / aborts" row.
    Abort,
    /// Announce a protocol version the supervisor must reject.
    BadHello,
    /// Provoke a real server-side protocol error on the first pane, to check the
    /// renderer notices a dead connection and exits fast (item 4).
    ProtocolError,
}

#[cfg(not(feature = "fault-injection"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// A placeholder so the call sites stay identical in default builds.
    #[allow(dead_code)]
    Never,
}

#[cfg(feature = "fault-injection")]
pub fn from_env() -> Option<Fault> {
    let raw = std::env::var("QGREET_FAULT").ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let fault = if raw == "hang" {
        Some(Fault::Hang)
    } else if raw == "segv" {
        Some(Fault::Abort)
    } else if raw == "bad-hello" {
        Some(Fault::BadHello)
    } else if raw == "protocol-error" {
        Some(Fault::ProtocolError)
    } else if let Some(seconds) = raw.strip_prefix("crash-after:") {
        let seconds = seconds.strip_suffix('s').unwrap_or(seconds);
        seconds.parse::<u64>().ok().map(Fault::CrashAfterSeconds)
    } else {
        None
    };
    match fault {
        Some(fault) => {
            tracing::warn!(?fault, "fault injection armed");
            Some(fault)
        }
        None => {
            tracing::warn!(value = raw, "ignoring unknown QGREET_FAULT");
            None
        }
    }
}

#[cfg(not(feature = "fault-injection"))]
pub fn from_env() -> Option<Fault> {
    if std::env::var_os("QGREET_FAULT").is_some() {
        tracing::warn!(
            "QGREET_FAULT is set but this build has no fault-injection feature; ignoring it"
        );
    }
    None
}

/// Arm the faults that do not need the event loop.
pub fn arm(fault: Option<Fault>) {
    #[cfg(feature = "fault-injection")]
    if let Some(Fault::CrashAfterSeconds(seconds)) = fault {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(seconds));
            tracing::error!(seconds, "injecting crash-after fault");
            std::process::exit(101);
        });
    }
    let _ = fault;
}

/// Apply a fault that must happen after startup (once the socket is live).
pub fn apply_after_startup(fault: Option<Fault>) {
    #[cfg(feature = "fault-injection")]
    match fault {
        Some(Fault::Hang) => {
            tracing::error!("injecting hang fault; the event loop will stop");
            loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            }
        }
        Some(Fault::Abort) => {
            tracing::error!("injecting segv fault (SIGABRT)");
            std::process::abort();
        }
        _ => {}
    }
    let _ = fault;
}

/// The protocol number announced in `hello`; overwritten by `bad-hello`.
pub fn protocol_version(fault: Option<Fault>) -> u32 {
    #[cfg(feature = "fault-injection")]
    if let Some(Fault::BadHello) = fault {
        tracing::error!("injecting bad-hello fault");
        return qgreet_proto::PROTOCOL_VERSION.wrapping_add(999);
    }
    let _ = fault;
    qgreet_proto::PROTOCOL_VERSION
}

#[cfg(all(test, feature = "fault-injection"))]
mod tests {
    use super::Fault;

    #[test]
    fn protocol_override_only_applies_to_bad_hello() {
        assert_eq!(
            super::protocol_version(Some(Fault::BadHello)),
            qgreet_proto::PROTOCOL_VERSION.wrapping_add(999)
        );
        assert_eq!(
            super::protocol_version(Some(Fault::Hang)),
            qgreet_proto::PROTOCOL_VERSION
        );
        assert_eq!(
            super::protocol_version(None),
            qgreet_proto::PROTOCOL_VERSION
        );
    }
}
