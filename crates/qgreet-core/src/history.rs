//! Persistent shuffle-bag history. JSON is atomically replaced so crashes cannot
//! leave a partially written state file behind. Invalid/missing history is fail-open.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    pub source_key: String,
    pub played: BTreeSet<String>,
    pub last: Option<String>,
    /// Pre-picked first video for the next boot; validates before consumption.
    pub pending: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Disk {
    version: u32,
    source_key: String,
    #[serde(default)]
    played: Vec<String>,
    #[serde(default)]
    last: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("history I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("history serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Load history. Missing, corrupt, unsupported, or invalid files become empty history.
pub fn load(path: &Path) -> Result<History, HistoryError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(History::default()),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "could not read history; starting fresh");
            return Ok(History::default());
        }
    };
    match serde_json::from_slice::<Disk>(&bytes) {
        Ok(disk) if disk.version == 1 => Ok(History {
            source_key: disk.source_key,
            played: disk.played.into_iter().collect(),
            last: disk.last,
            pending: disk.pending,
        }),
        Ok(_) => {
            tracing::warn!(path = %path.display(), "ignoring history with unsupported version");
            Ok(History::default())
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "ignoring corrupt history");
            Ok(History::default())
        }
    }
}

/// Atomically save history (temp file + fsync + rename).
pub fn save(path: &Path, history: &History) -> Result<(), HistoryError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let disk = Disk {
        version: 1,
        source_key: history.source_key.clone(),
        played: history.played.iter().cloned().collect(),
        last: history.last.clone(),
        pending: history.pending.clone(),
    };
    let bytes = serde_json::to_vec(&disk)?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::fs;

    #[test]
    fn history_round_trip_includes_optional_pending() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state/history.json");
        let history = History {
            source_key: "source-set".into(),
            played: BTreeSet::from(["/v/a.mp4".into(), "/v/b.mp4".into()]),
            last: Some("/v/b.mp4".into()),
            pending: Some("/v/c.mp4".into()),
        };
        save(&path, &history).expect("save");
        assert_eq!(load(&path).expect("load"), history);
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn old_history_without_pending_loads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.json");
        fs::write(
            &path,
            r#"{"version":1,"sourceKey":"key","played":["a"],"last":"a"}"#,
        )
        .expect("write");
        let loaded = load(&path).expect("load");
        assert_eq!(loaded.source_key, "key");
        assert_eq!(loaded.pending, None);
        assert_eq!(loaded.played, BTreeSet::from(["a".to_string()]));
    }

    #[test]
    fn corrupt_missing_and_unreadable_history_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            load(&dir.path().join("missing.json")).expect("missing"),
            History::default()
        );
        let path = dir.path().join("bad.json");
        fs::write(&path, b"{ invalid").expect("write");
        assert_eq!(load(&path).expect("corrupt"), History::default());
        fs::write(&path, [0xff, 0xfe, 0xfd]).expect("write non-utf8");
        assert_eq!(load(&path).expect("non-utf8"), History::default());
    }

    #[test]
    fn unsupported_version_and_wrong_pending_type_are_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.json");
        fs::write(
            &path,
            r#"{"version":2,"sourceKey":"k","played":["a"],"last":"a"}"#,
        )
        .expect("write");
        assert_eq!(load(&path).expect("version 2"), History::default());
        fs::write(
            &path,
            r#"{"version":1,"sourceKey":"k","played":["a"],"last":"a","pending":7}"#,
        )
        .expect("write");
        assert_eq!(load(&path).expect("bad pending"), History::default());
    }

    #[test]
    fn atomic_save_fails_cleanly_for_unwritable_location() {
        assert!(
            save(
                std::path::Path::new("/proc/qgreet-nope/history.json"),
                &History::default()
            )
            .is_err()
        );
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_history_bytes_never_panic(
            bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..8192)
        ) {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("history.json");
            fs::write(&path, bytes).expect("temp file");
            let loaded = load(&path).expect("load is fail-open");
            proptest::prop_assert!(loaded.played.len() <= 8192);
        }
    }
}
