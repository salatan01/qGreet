//! XDG-aware state/cache paths and stable playlist source-set fingerprints.

use std::env as process_env;
use std::path::PathBuf;

/// Environment-derived locations used by the greeter's persistent state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Env {
    pub home: PathBuf,
    pub state_home: Option<PathBuf>,
    pub cache_home: Option<PathBuf>,
}

impl Env {
    /// Build path settings with XDG defaults for an explicit home directory.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            state_home: None,
            cache_home: None,
        }
    }

    /// Read `HOME`, `XDG_STATE_HOME`, and `XDG_CACHE_HOME` from the process.
    pub fn from_process() -> Self {
        let home = process_env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let state_home = nonempty_path("XDG_STATE_HOME");
        let cache_home = nonempty_path("XDG_CACHE_HOME");
        Self {
            home,
            state_home,
            cache_home,
        }
    }

    /// Directory containing qGreet's state files.
    pub fn state_dir(&self) -> PathBuf {
        self.state_home
            .clone()
            .unwrap_or_else(|| self.home.join(".local/state"))
            .join("qgreet")
    }

    /// Path to the persisted shuffle-bag history.
    pub fn history_path(&self) -> PathBuf {
        self.state_dir().join("history.json")
    }

    /// Directory containing cached startup posters.
    pub fn poster_cache_dir(&self) -> PathBuf {
        self.cache_home
            .clone()
            .unwrap_or_else(|| self.home.join(".cache"))
            .join("qgreet/posters")
    }
}

/// Return the history file path for the supplied environment.
pub fn history_path(env: &Env) -> PathBuf {
    env.history_path()
}

/// Return the poster cache directory for the supplied environment.
pub fn poster_cache_dir(env: &Env) -> PathBuf {
    env.poster_cache_dir()
}

/// Compute a stable, ordered fingerprint of source directories and recursion.
///
/// The versioned FNV-1a encoding avoids process-random hash seeds and uses
/// length-prefixing so different path boundaries cannot collide trivially.
pub fn source_set_key(directories: &[PathBuf], recursive: bool) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let mut hash = OFFSET_BASIS;
    let mut feed = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    };

    for byte in (directories.len() as u64).to_le_bytes() {
        feed(byte);
    }
    for directory in directories {
        let path = directory.to_string_lossy();
        let bytes = path.as_bytes();
        for byte in (bytes.len() as u64).to_le_bytes() {
            feed(byte);
        }
        for byte in bytes {
            feed(*byte);
        }
    }
    feed(u8::from(recursive));
    format!("v1-{hash:016x}")
}

fn nonempty_path(name: &str) -> Option<PathBuf> {
    process_env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::{Env, history_path, poster_cache_dir, source_set_key};
    use std::path::PathBuf;

    #[test]
    fn history_and_poster_paths_use_documented_defaults() {
        let env = Env::new("/home/test-user");
        assert_eq!(
            history_path(&env),
            PathBuf::from("/home/test-user/.local/state/qgreet/history.json")
        );
        assert_eq!(
            poster_cache_dir(&env),
            PathBuf::from("/home/test-user/.cache/qgreet/posters")
        );
    }

    #[test]
    fn xdg_state_and_cache_overrides_are_used() {
        let env = Env {
            home: PathBuf::from("/home/test-user"),
            state_home: Some(PathBuf::from("/state/custom")),
            cache_home: Some(PathBuf::from("/cache/custom")),
        };
        assert_eq!(
            history_path(&env),
            PathBuf::from("/state/custom/qgreet/history.json")
        );
        assert_eq!(
            poster_cache_dir(&env),
            PathBuf::from("/cache/custom/qgreet/posters")
        );
    }

    #[test]
    fn source_key_is_stable_but_sensitive_to_order_contents_and_recursive_flag() {
        let dirs = vec![PathBuf::from("/media/a"), PathBuf::from("/media/b")];
        let key = source_set_key(&dirs, false);
        assert_eq!(key, source_set_key(&dirs, false));
        assert_ne!(key, source_set_key(&dirs, true));
        assert_ne!(key, source_set_key(&[PathBuf::from("/media/a")], false));
        assert_ne!(
            key,
            source_set_key(
                &[PathBuf::from("/media/b"), PathBuf::from("/media/a")],
                false
            )
        );
    }
}
