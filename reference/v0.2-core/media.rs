//! Folder scanning with cheap validation, so obviously broken files never
//! reach the player.

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

pub const EXTENSIONS: &[&str] = &["mp4", "mkv", "webm", "mov", "m4v", "avi"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub url: String,
}

/// Percent-encode a path into a file:// URL.
pub fn file_url(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Container sniffing on the first bytes. False negatives would hide a good
/// file, so each family accepts every header it can legitimately start with.
pub fn looks_like_video(ext: &str, head: &[u8]) -> bool {
    match ext {
        "mp4" | "m4v" | "mov" => {
            head.len() >= 8
                && matches!(
                    &head[4..8],
                    b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip" | b"pnot"
                )
        }
        "mkv" | "webm" => head.len() >= 4 && head[..4] == [0x1A, 0x45, 0xDF, 0xA3],
        "avi" => head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"AVI ",
        _ => false,
    }
}

fn ext_of(name: &str) -> Option<String> {
    let (_, ext) = name.rsplit_once('.')?;
    let ext = ext.to_ascii_lowercase();
    EXTENSIONS.contains(&ext.as_str()).then_some(ext)
}

/// Sorted by name. Unreadable, empty and non-video files are skipped (and
/// logged once per scan).
pub fn scan(dir: &Path) -> Vec<Entry> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let Some(name) = ent.file_name().to_str().map(str::to_string) else { continue };
        let Some(ext) = ext_of(&name) else { continue };
        let path = ent.path();
        let Ok(meta) = fs::metadata(&path) else { continue }; // follows symlinks
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let mut head = [0u8; 16];
        let ok = File::open(&path)
            .and_then(|mut f| f.read(&mut head))
            .map(|n| looks_like_video(&ext, &head[..n]))
            .unwrap_or(false);
        if !ok {
            eprintln!("qgreet-core: skipping {name}: not a readable {ext} video");
            continue;
        }
        out.push(Entry { url: file_url(&path), name });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4() -> Vec<u8> {
        let mut v = vec![0, 0, 0, 0x18];
        v.extend_from_slice(b"ftypisom");
        v.extend_from_slice(&[0; 32]);
        v
    }

    #[test]
    fn url_is_percent_encoded() {
        assert_eq!(file_url(Path::new("/a b/c#d.mp4")), "file:///a%20b/c%23d.mp4");
        assert_eq!(file_url(Path::new("/h/ü.mp4")), "file:///h/%C3%BC.mp4");
        assert_eq!(file_url(Path::new("/plain/x-y_z.mp4")), "file:///plain/x-y_z.mp4");
    }

    #[test]
    fn sniffing() {
        assert!(looks_like_video("mp4", &mp4()));
        assert!(looks_like_video("mkv", &[0x1A, 0x45, 0xDF, 0xA3, 1, 2]));
        assert!(looks_like_video("avi", b"RIFF\x00\x00\x00\x00AVI LIST"));
        assert!(!looks_like_video("mp4", b"hello world, not a video"));
        assert!(!looks_like_video("mkv", b"ftypisom"));
        assert!(!looks_like_video("mp4", b""));
    }

    #[test]
    fn scan_filters_sorts_and_validates() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("b.mp4"), mp4()).unwrap();
        fs::write(d.path().join("A.MP4"), mp4()).unwrap(); // case-insensitive extension
        fs::write(d.path().join("empty.mp4"), b"").unwrap();
        fs::write(d.path().join("fake.mp4"), b"this is text pretending to be video").unwrap();
        fs::write(d.path().join("notes.txt"), b"x").unwrap();
        fs::create_dir(d.path().join("dir.mp4")).unwrap();
        let names: Vec<_> = scan(d.path()).into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["A.MP4", "b.mp4"]);
    }

    #[test]
    fn missing_folder_is_empty() {
        assert!(scan(Path::new("/no/such/folder")).is_empty());
    }
}
