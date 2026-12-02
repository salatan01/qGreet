//! Bounded cleanup for the optional cached first-frame posters.

use qgreet_proto::poster::key;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupReport {
    pub removed_missing_video: usize,
    pub removed_for_cap: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("poster cache I/O: {0}")]
    Io(#[from] io::Error),
}

/// Return the cache key for a video file from its absolute path, size and mtime.
pub fn video_key(video: &Path) -> Result<String, CacheError> {
    let absolute = if video.is_absolute() {
        video.to_path_buf()
    } else {
        std::env::current_dir()?.join(video)
    };
    let metadata = fs::metadata(&absolute)?;
    let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    Ok(key(&absolute, metadata.len(), modified))
}

/// Remove orphan poster files and then least-recently-modified posters until
/// the directory is at most `cap_mb` MiB. Only `*.poster` files are managed.
pub fn cleanup(
    cache_dir: &Path,
    cap_mb: u64,
    videos: &[PathBuf],
) -> Result<CleanupReport, CacheError> {
    if !cache_dir.exists() {
        return Ok(CleanupReport {
            removed_missing_video: 0,
            removed_for_cap: 0,
            bytes_before: 0,
            bytes_after: 0,
        });
    }
    let mut live_keys = HashSet::new();
    for video in videos {
        if let Ok(video_key) = video_key(video) {
            live_keys.insert(video_key);
        }
    }
    let mut posters = Vec::new();
    let mut report = CleanupReport {
        removed_missing_video: 0,
        removed_for_cap: 0,
        bytes_before: 0,
        bytes_after: 0,
    };
    for entry in fs::read_dir(cache_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("poster") {
            continue;
        }
        let metadata = entry.metadata()?;
        if !metadata.is_file() {
            continue;
        }
        let size = metadata.len();
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("");
        if !live_keys.contains(stem) {
            fs::remove_file(&path)?;
            report.removed_missing_video = report.removed_missing_video.saturating_add(1);
        } else {
            report.bytes_before = report.bytes_before.saturating_add(size);
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            posters.push((modified, path, size));
        }
    }
    posters.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    report.bytes_after = report.bytes_before;
    let cap_bytes = cap_mb.saturating_mul(1024 * 1024);
    for (_, path, size) in posters {
        if report.bytes_after <= cap_bytes {
            break;
        }
        fs::remove_file(path)?;
        report.bytes_after = report.bytes_after.saturating_sub(size);
        report.removed_for_cap = report.removed_for_cap.saturating_add(1);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use qgreet_proto::poster::Poster;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    fn video(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, b"video data").expect("video");
        path
    }

    fn poster(cache: &Path, video: &Path, extra_bytes: usize) -> PathBuf {
        let metadata = fs::metadata(video).expect("metadata");
        let mtime = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let path = cache.join(format!("{}.poster", key(video, metadata.len(), mtime)));
        let mut bytes = Poster::new(1, 1, vec![0; 4])
            .expect("poster")
            .encode()
            .expect("encode");
        bytes.resize(16 + extra_bytes, 0);
        fs::write(&path, bytes).expect("poster file");
        path
    }

    #[test]
    fn removes_posters_whose_video_is_gone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path().join("posters");
        let videos = dir.path().join("videos");
        fs::create_dir_all(&cache).expect("cache");
        fs::create_dir_all(&videos).expect("videos");
        let live = video(&videos, "live.mp4");
        let deleted = video(&videos, "deleted.mp4");
        let live_poster = poster(&cache, &live, 0);
        let stale_poster = poster(&cache, &deleted, 0);
        fs::remove_file(&deleted).expect("delete video");

        let report = cleanup(&cache, 64, &[live]).expect("cleanup");
        assert_eq!(report.removed_missing_video, 1);
        assert!(live_poster.exists());
        assert!(!stale_poster.exists());
    }

    #[test]
    fn enforces_the_cap_oldest_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path().join("posters");
        let videos = dir.path().join("videos");
        fs::create_dir_all(&cache).expect("cache");
        fs::create_dir_all(&videos).expect("videos");
        let a = video(&videos, "a.mp4");
        let b = video(&videos, "b.mp4");
        let c = video(&videos, "c.mp4");
        let pa = poster(&cache, &a, 700_000);
        std::thread::sleep(Duration::from_millis(20));
        let pb = poster(&cache, &b, 700_000);
        std::thread::sleep(Duration::from_millis(20));
        let pc = poster(&cache, &c, 700_000);

        let report = cleanup(&cache, 1, &[a, b, c]).expect("cleanup");
        assert_eq!(report.removed_for_cap, 2);
        assert!(!pa.exists(), "oldest poster removed first");
        assert!(!pb.exists(), "next-oldest removed to meet the cap");
        assert!(pc.exists(), "newest poster survives");
        assert!(report.bytes_after <= 1024 * 1024);
    }

    #[test]
    fn a_missing_cache_directory_is_a_no_op() {
        let dir = tempfile::tempdir().expect("tempdir");
        let report = cleanup(&dir.path().join("absent"), 64, &[]).expect("cleanup");
        assert_eq!(
            report,
            CleanupReport {
                removed_missing_video: 0,
                removed_for_cap: 0,
                bytes_before: 0,
                bytes_after: 0,
            }
        );
    }

    #[test]
    fn the_key_changes_when_the_video_size_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = video(dir.path(), "a.mp4");
        let first = video_key(&path).expect("key");
        fs::write(&path, b"a different, longer video").expect("rewrite");
        let second = video_key(&path).expect("key");
        assert_ne!(first, second);
        assert!(video_key(&dir.path().join("missing.mp4")).is_err());
    }
}
