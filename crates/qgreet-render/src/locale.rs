//! Establish libmpv's required numeric locale once, at process startup.
//!
//! libmpv refuses to initialise unless `LC_NUMERIC` is `"C"`. Rust never calls
//! `setlocale(3)`, so the C locale is normally already in effect; this makes the
//! contract explicit and fails open (the caller only logs) if it ever changes.

use std::ffi::CString;

/// Set only `LC_NUMERIC`, leaving translated messages and time formatting alone.
///
/// Must run on the main thread before any thread is spawned (see `main`).
pub(crate) fn ensure_numeric_locale() -> Result<(), String> {
    let locale = CString::new("C").map_err(|error| error.to_string())?;
    // SAFETY: `setlocale` mutates process-global state that is not thread-safe,
    // so the caller invokes this first thing in `main`, before `wl::run` spawns
    // any thread or creates the libmpv handle; `locale` outlives the call.
    let result = unsafe { libc::setlocale(libc::LC_NUMERIC, locale.as_ptr()) };
    if result.is_null() {
        Err("setlocale(LC_NUMERIC, C) failed".to_owned())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::ensure_numeric_locale;
    use std::ffi::CStr;

    #[test]
    fn locale_is_c_when_setup_succeeds() {
        ensure_numeric_locale().expect("setlocale");
        // SAFETY: setlocale returns a static C string, and no code changes it
        // between the call above and this read in the single-threaded test.
        let current = unsafe { libc::setlocale(libc::LC_NUMERIC, std::ptr::null()) };
        assert!(!current.is_null());
        // SAFETY: setlocale returned a valid NUL-terminated string.
        let current = unsafe { CStr::from_ptr(current) };
        assert_eq!(current.to_bytes(), b"C");
    }
}
