//! Persistent "already played" set. Written atomically (tmp + fsync + rename)
//! so a crash or power cut can never leave a half-written file behind.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

#[derive(Debug, Default, PartialEq)]
pub struct History {
    pub played: BTreeSet<String>,
    pub last: String,
}

#[derive(Serialize, Deserialize)]
struct Disk {
    version: u32,
    dir: String,
    #[serde(default)]
    played: Vec<String>,
    #[serde(default)]
    last: String,
}

/// Anything wrong with the file (missing, corrupt, for another folder) just
/// means "no history".
pub fn load(path: &Path, dir: &str) -> History {
    let Ok(text) = fs::read_to_string(path) else { return History::default() };
    match serde_json::from_str::<Disk>(&text) {
        Ok(d) if d.dir == dir => History { played: d.played.into_iter().collect(), last: d.last },
        Ok(_) => History::default(),
        Err(e) => {
            eprintln!("qgreet-core: ignoring corrupt history {}: {e}", path.display());
            History::default()
        }
    }
}

pub fn save(path: &Path, dir: &str, played: &BTreeSet<String>, last: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let disk = Disk {
        version: 1,
        dir: dir.to_string(),
        played: played.iter().cloned().collect(),
        last: last.to_string(),
    };
    let json = serde_json::to_vec(&disk).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&json)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("state/history.json");
        let played: BTreeSet<String> = ["a.mp4", "b.mp4"].iter().map(|s| s.to_string()).collect();
        save(&p, "/vids", &played, "b.mp4").unwrap();
        let h = load(&p, "/vids");
        assert_eq!(h.played, played);
        assert_eq!(h.last, "b.mp4");
        assert!(!p.with_extension("json.tmp").exists(), "tmp must be renamed away");
    }

    #[test]
    fn other_folder_is_ignored() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("h.json");
        save(&p, "/vids", &BTreeSet::from(["a.mp4".to_string()]), "a.mp4").unwrap();
        assert_eq!(load(&p, "/elsewhere"), History::default());
    }

    #[test]
    fn missing_and_corrupt_are_empty() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(load(&d.path().join("nope.json"), "/v"), History::default());
        let p = d.path().join("bad.json");
        fs::write(&p, "{ not json").unwrap();
        assert_eq!(load(&p, "/v"), History::default());
        fs::write(&p, "").unwrap();
        assert_eq!(load(&p, "/v"), History::default());
    }

    #[test]
    fn unwritable_location_errors_instead_of_panicking() {
        let r = save(Path::new("/proc/definitely/not/writable/h.json"), "/v", &BTreeSet::new(), "");
        assert!(r.is_err());
    }
}
