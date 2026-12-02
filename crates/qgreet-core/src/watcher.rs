//! Filesystem watcher for config hot-reload.
//!
//! `notify` emits a burst of events for a single save (create temp, write, rename).
//! We watch the *parent directory* so atomic replacements are still seen, and turn
//! each burst into one signal after a quiet period (`300 ms` by default).

use notify::{Config, Event, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Default quiet period for coalescing save bursts.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(300);

/// Errors raised while setting up or polling the watcher.
#[derive(Debug, thiserror::Error)]
pub enum WatchError {
    #[error("cannot watch {path}: {source}")]
    Watch {
        path: PathBuf,
        #[source]
        source: notify::Error,
    },
    #[error("config watcher channel closed")]
    ChannelClosed,
    #[error("config path has no parent directory: {0}")]
    NoParent(PathBuf),
}

/// Watches one config file by watching its parent directory.
pub struct ConfigWatcher {
    /// Dropping the watcher stops the backend thread.
    _watcher: RecommendedWatcher,
    receiver: Receiver<notify::Result<Event>>,
    path: PathBuf,
    debounce: Duration,
}

impl std::fmt::Debug for ConfigWatcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConfigWatcher")
            .field("path", &self.path)
            .field("debounce", &self.debounce)
            .finish_non_exhaustive()
    }
}

impl ConfigWatcher {
    /// Watch `path` with the documented 300 ms debounce.
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, WatchError> {
        Self::with_debounce(path, DEFAULT_DEBOUNCE)
    }

    /// Watch `path`, coalescing events that arrive within `debounce` of each other.
    pub fn with_debounce(path: impl Into<PathBuf>, debounce: Duration) -> Result<Self, WatchError> {
        let path = path.into();
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let directory = std::fs::canonicalize(&parent).unwrap_or(parent);

        let (sender, receiver) = mpsc::channel();
        let mut watcher = RecommendedWatcher::new(
            move |event| {
                // A closed receiver just means the watcher is being dropped.
                let _send_result = sender.send(event);
            },
            Config::default().with_event_kinds(EventKindMask::CORE),
        )
        .map_err(|source| WatchError::Watch {
            path: directory.clone(),
            source,
        })?;
        watcher
            .watch(&directory, RecursiveMode::NonRecursive)
            .map_err(|source| WatchError::Watch {
                path: directory.clone(),
                source,
            })?;

        Ok(Self {
            _watcher: watcher,
            receiver,
            path,
            debounce,
        })
    }

    /// The file this watcher reports changes for.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Block until a change settles or `timeout` expires.
    ///
    /// Returns `true` if at least one relevant event arrived, `false` on a clean
    /// timeout. Watcher errors are logged and treated as a reason to reload, since
    /// re-reading the config is always safe.
    pub fn wait_for_change(&mut self, timeout: Duration) -> Result<bool, WatchError> {
        let started = Instant::now();
        let mut quiet_deadline: Option<Instant> = None;
        let mut changed = false;

        loop {
            let now = Instant::now();
            let deadline = quiet_deadline
                .map(|quiet| quiet.min(started + timeout))
                .unwrap_or(started + timeout);
            let Some(remaining) = deadline.checked_duration_since(now) else {
                return Ok(changed);
            };
            match self.receiver.recv_timeout(remaining) {
                Ok(Ok(_event)) => {
                    changed = true;
                    quiet_deadline = Some(Instant::now() + self.debounce);
                }
                Ok(Err(error)) => {
                    // Backends report overflow/errors asynchronously; a re-read is cheap
                    // and cannot make things worse.
                    tracing::warn!(path = %self.path.display(), %error, "config watcher error; scheduling reload");
                    changed = true;
                    quiet_deadline = Some(Instant::now() + self.debounce);
                }
                Err(RecvTimeoutError::Timeout) => return Ok(changed),
                Err(RecvTimeoutError::Disconnected) => return Err(WatchError::ChannelClosed),
            }
        }
    }
}

/// Any event in the watched directory may mean the config file changed; a rename
/// reports both the temp name and the target, and directory-only events are
/// backend-dependent. Reloading the config is idempotent, so err on the side of
/// reporting a change (the `Event` itself is intentionally not filtered).
#[cfg(test)]
mod tests {
    use super::{ConfigWatcher, WatchError};
    use std::fs;
    use std::path::Path;
    use std::time::Duration;

    fn write_atomic(path: &Path, contents: &str) {
        let temp = path.with_extension("json.tmp");
        fs::write(&temp, contents).expect("write temp config");
        fs::rename(&temp, path).expect("rename config");
    }

    #[test]
    fn reports_an_atomic_replace_after_the_debounce() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"mode":"random"}"#).expect("initial config");
        let mut watcher = ConfigWatcher::new(&path).expect("watcher");

        write_atomic(&path, r#"{"mode":"sequential"}"#);
        assert!(
            watcher
                .wait_for_change(Duration::from_secs(3))
                .expect("wait"),
            "atomic replace must be observed"
        );
    }

    #[test]
    fn reports_an_in_place_edit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        fs::write(&path, "{}").expect("initial config");
        let mut watcher =
            ConfigWatcher::with_debounce(&path, Duration::from_millis(50)).expect("watcher");

        fs::write(&path, r#"{"blur":false}"#).expect("edit config");
        assert!(
            watcher
                .wait_for_change(Duration::from_secs(3))
                .expect("wait")
        );
    }

    #[test]
    fn a_quiet_file_times_out_without_a_signal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        fs::write(&path, "{}").expect("initial config");
        let mut watcher =
            ConfigWatcher::with_debounce(&path, Duration::from_millis(25)).expect("watcher");

        assert!(
            !watcher
                .wait_for_change(Duration::from_millis(250))
                .expect("wait"),
            "no writes means no change"
        );
    }

    #[test]
    fn a_missing_config_directory_is_an_error_not_a_panic() {
        let result = ConfigWatcher::new("/definitely/not/a/qgreet/config.json");
        assert!(matches!(result, Err(WatchError::Watch { .. })));
    }
}
