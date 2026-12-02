//! Process exit codes shared by both binaries (`docs/PROTOCOL.md`).

/// Unlocked, clean quit, or the compositor went away. The supervisor exits 0 too.
pub const CLEAN: i32 = 0;

/// `EXIT_NO_RETRY`: this host can never work (no layer-shell, no EGL, protocol
/// mismatch). The supervisor logs it, exits 0 and lets the desktop through.
pub const NO_RETRY: i32 = 10;
