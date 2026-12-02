//! Filesystem media discovery with inexpensive container-header validation.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Video filename extensions accepted by the scanner (case-insensitive).
pub const EXTENSIONS: &[&str] = &["mp4", "m4v", "mov", "mkv", "webm", "avi"];

/// A discovered video, including its filesystem path and renderer-ready URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub url: String,
}

/// Convert a filesystem path to a percent-encoded `file://` URL.
///
/// The path should be absolute; scanner results are rooted at configured source
/// paths and retain the path spelling returned by the filesystem.
pub fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for byte in path.to_string_lossy().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                url.push(char::from(*byte));
            }
            _ => url.push_str(&format!("%{byte:02X}")),
        }
    }
    url
}

/// Return whether the header matches the container family named by `extension`.
pub fn looks_like_video(extension: &str, header: &[u8]) -> bool {
    match extension.to_ascii_lowercase().as_str() {
        "mp4" | "m4v" | "mov" => header.get(4..8).is_some_and(|brand| {
            matches!(
                brand,
                b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip" | b"pnot"
            )
        }),
        "mkv" | "webm" => header.get(..4) == Some(&[0x1a, 0x45, 0xdf, 0xa3]),
        "avi" => header.get(..4) == Some(b"RIFF") && header.get(8..12) == Some(b"AVI "),
        _ => false,
    }
}

fn extension_of(path: &Path) -> Option<String> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    EXTENSIONS
        .iter()
        .any(|supported| *supported == extension)
        .then_some(extension)
}

/// Scan configured source directories for readable, non-empty video files.
///
/// Symlinks are followed, including symlinked directories when `recursive` is
/// enabled. Canonical directory tracking prevents symlink cycles. Unreadable
/// folders/files and files whose contents do not match their extension are
/// skipped and logged. Results are deduplicated by path and sorted by path.
pub fn scan(directories: &[PathBuf], recursive: bool) -> Vec<Entry> {
    let mut pending_directories = directories.to_vec();
    let mut visited_directories = HashSet::new();
    let mut visited_files = HashSet::new();
    let mut entries = Vec::new();

    while let Some(directory) = pending_directories.pop() {
        match fs::metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                tracing::debug!(path = %directory.display(), "media source is not a directory");
                continue;
            }
            Err(error) => {
                tracing::debug!(path = %directory.display(), %error, "skipping unreadable media source");
                continue;
            }
        }

        let canonical = match fs::canonicalize(&directory) {
            Ok(path) => path,
            Err(error) => {
                tracing::debug!(path = %directory.display(), %error, "could not resolve media directory");
                continue;
            }
        };
        if !visited_directories.insert(canonical) {
            continue;
        }

        let read_dir = match fs::read_dir(&directory) {
            Ok(read_dir) => read_dir,
            Err(error) => {
                tracing::debug!(path = %directory.display(), %error, "skipping unreadable media directory");
                continue;
            }
        };

        for child in read_dir {
            let child = match child {
                Ok(child) => child,
                Err(error) => {
                    tracing::debug!(path = %directory.display(), %error, "skipping unreadable directory entry");
                    continue;
                }
            };
            let path = child.path();
            let metadata = match fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    tracing::debug!(path = %path.display(), %error, "skipping unreadable media entry");
                    continue;
                }
            };
            if metadata.is_dir() {
                if recursive {
                    pending_directories.push(path);
                }
                continue;
            }
            if !metadata.is_file() || metadata.len() == 0 {
                continue;
            }
            if !visited_files.insert(path.clone()) {
                continue;
            }
            let Some(extension) = extension_of(&path) else {
                continue;
            };
            let mut header = [0_u8; 16];
            let sniffed = File::open(&path)
                .and_then(|mut file| file.read(&mut header))
                .map(|length| {
                    looks_like_video(&extension, header.get(..length).unwrap_or_default())
                });
            match sniffed {
                Ok(true) => {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    entries.push(Entry {
                        url: file_url(&path),
                        path,
                        name,
                    });
                }
                Ok(false) => {
                    tracing::debug!(path = %path.display(), extension, "skipping file with non-video header");
                }
                Err(error) => {
                    tracing::debug!(path = %path.display(), %error, "skipping unreadable media file");
                }
            }
        }
    }

    entries.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.path.cmp(&right.path))
    });
    entries
}

#[cfg(test)]
mod tests {
    use super::{Entry, file_url, looks_like_video, scan};
    use std::fs;
    use std::path::{Path, PathBuf};

    fn mp4() -> Vec<u8> {
        let mut bytes = vec![0, 0, 0, 0x18];
        bytes.extend_from_slice(b"ftypisom");
        bytes.extend_from_slice(&[0; 16]);
        bytes
    }

    fn mkv() -> Vec<u8> {
        vec![0x1a, 0x45, 0xdf, 0xa3, 0x93, 0x42]
    }

    #[test]
    fn scans_one_or_many_directories_filters_and_sorts() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        fs::create_dir_all(&first).expect("first directory");
        fs::create_dir_all(&second).expect("second directory");
        fs::write(first.join("z.MP4"), mp4()).expect("mp4 file");
        fs::write(first.join("fake.mp4"), b"ordinary text, not a video")
            .expect("renamed text file");
        fs::write(first.join("empty.mkv"), []).expect("empty video file");
        fs::write(second.join("a.webm"), mkv()).expect("webm file");
        fs::write(second.join("ignore.txt"), mp4()).expect("unsupported extension");

        let one = scan(std::slice::from_ref(&first), false);
        assert_eq!(
            one,
            vec![Entry {
                path: first.join("z.MP4"),
                name: "z.MP4".to_owned(),
                url: file_url(&first.join("z.MP4")),
            }]
        );

        let multiple = scan(&[first.clone(), second.clone()], false);
        assert_eq!(
            multiple
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a.webm", "z.MP4"]
        );
    }

    #[test]
    fn recursive_scan_descends_and_follows_file_and_directory_symlinks() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let root = temp.path().join("root");
        let nested = root.join("nested");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&nested).expect("nested directory");
        fs::create_dir_all(&outside).expect("outside directory");
        fs::write(nested.join("inside.mp4"), mp4()).expect("nested file");
        fs::write(outside.join("linked.mkv"), mkv()).expect("linked target");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(outside.join("linked.mkv"), root.join("file-link.mkv")).expect("file symlink");
            symlink(&outside, root.join("directory-link")).expect("directory symlink");
            symlink(&root, outside.join("cycle")).expect("cycle symlink");
        }

        let flat = scan(std::slice::from_ref(&root), false);
        assert_eq!(
            flat.iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["file-link.mkv"],
            "non-recursive scan sees direct file symlinks but must not descend"
        );

        let recursive = scan(std::slice::from_ref(&root), true);
        #[cfg(unix)]
        assert_eq!(
            recursive
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["file-link.mkv", "inside.mp4", "linked.mkv"]
        );
        #[cfg(not(unix))]
        assert_eq!(
            recursive
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["inside.mp4"]
        );
    }

    #[test]
    fn sniffing_checks_supported_container_signatures() {
        assert!(looks_like_video("mp4", &mp4()));
        assert!(looks_like_video("m4v", b"\0\0\0\x18ftypisom"));
        assert!(looks_like_video("mov", b"\0\0\0\x18moov"));
        assert!(looks_like_video("mkv", &[0x1a, 0x45, 0xdf, 0xa3]));
        assert!(looks_like_video("webm", &[0x1a, 0x45, 0xdf, 0xa3]));
        assert!(looks_like_video("avi", b"RIFF\x00\x00\x00\x00AVI "));
        assert!(!looks_like_video("mp4", b"this is renamed text"));
        assert!(!looks_like_video("mkv", b"ftypisom"));
        assert!(!looks_like_video("unknown", &mp4()));
    }

    #[test]
    fn file_urls_percent_encode_reserved_and_non_ascii_bytes() {
        assert_eq!(
            file_url(Path::new("/a b/c#d.mp4")),
            "file:///a%20b/c%23d.mp4"
        );
        assert_eq!(
            file_url(Path::new("/home/ü.mp4")),
            "file:///home/%C3%BC.mp4"
        );
        assert_eq!(
            file_url(Path::new("/plain/x-y_z~.mp4")),
            "file:///plain/x-y_z~.mp4"
        );
    }

    #[test]
    fn missing_source_directory_is_empty() {
        let missing: PathBuf = PathBuf::from("/definitely/not/a/qgreet/media/source");
        assert!(scan(&[missing], true).is_empty());
    }
}
