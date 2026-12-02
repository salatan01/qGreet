//! `QGP1` poster files: the cached first frame of the video that is about to play
//! (`docs/ARCHITECTURE.md` 5b). Every failure mode is an error value, never a panic:
//! a missing or corrupt poster just means the renderer falls back to the gradient.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// File magic, first four bytes.
pub const MAGIC: &[u8; 4] = b"QGP1";
/// Magic (4) + width (4) + height (4).
pub const HEADER_LEN: usize = 12;
/// Larger than any sane poster; also used to reject absurd headers before allocating.
pub const MAX_DIMENSION: u32 = 8192;
/// Hard cap on the pixel payload (64 MiB) so a hostile header cannot exhaust memory.
pub const MAX_PIXEL_BYTES: usize = 64 * 1024 * 1024;

/// A decoded poster: RGBA8, row-major, top row first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Poster {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum PosterError {
    #[error("poster is too short ({0} bytes)")]
    TooShort(usize),
    #[error("bad poster magic (expected QGP1)")]
    BadMagic,
    #[error("poster dimensions are zero")]
    ZeroSize,
    #[error("poster dimensions {width}x{height} are absurd")]
    DimensionsTooLarge { width: u32, height: u32 },
    #[error("poster pixel buffer is {actual} bytes, expected {expected}")]
    SizeMismatch { expected: usize, actual: usize },
    #[error("poster I/O: {0}")]
    Io(#[from] std::io::Error),
}

impl Poster {
    /// Validate dimensions and the pixel buffer length.
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, PosterError> {
        let expected = checked_pixel_bytes(width, height)?;
        if rgba.len() != expected {
            return Err(PosterError::SizeMismatch {
                expected,
                actual: rgba.len(),
            });
        }
        Ok(Poster {
            width,
            height,
            rgba,
        })
    }

    /// Encode as `QGP1` + width + height + RGBA8.
    pub fn encode(&self) -> Result<Vec<u8>, PosterError> {
        let expected = checked_pixel_bytes(self.width, self.height)?;
        if self.rgba.len() != expected {
            return Err(PosterError::SizeMismatch {
                expected,
                actual: self.rgba.len(),
            });
        }
        let mut out = Vec::with_capacity(HEADER_LEN + expected);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.rgba);
        Ok(out)
    }

    /// Decode and fully validate a poster file image.
    pub fn decode(bytes: &[u8]) -> Result<Self, PosterError> {
        if bytes.len() < HEADER_LEN {
            return Err(PosterError::TooShort(bytes.len()));
        }
        let (header, pixels) = bytes.split_at(HEADER_LEN);
        let magic = header.get(..4).unwrap_or_default();
        if magic != MAGIC {
            return Err(PosterError::BadMagic);
        }
        let width = u32::from_le_bytes(header.get(4..8).and_then(as_array).unwrap_or([0; 4]));
        let height = u32::from_le_bytes(header.get(8..12).and_then(as_array).unwrap_or([0; 4]));
        let expected = checked_pixel_bytes(width, height)?;
        if pixels.len() < expected {
            return Err(PosterError::TooShort(bytes.len()));
        }
        if pixels.len() > expected {
            return Err(PosterError::SizeMismatch {
                expected,
                actual: pixels.len(),
            });
        }
        Ok(Poster {
            width,
            height,
            rgba: pixels.to_vec(),
        })
    }

    /// Read a poster file; any I/O or validation failure is an error.
    pub fn read(path: &Path) -> Result<Self, PosterError> {
        Self::decode(&fs::read(path)?)
    }

    /// Write atomically (temp file + fsync + rename), creating the parent directory.
    pub fn write_atomic(&self, path: &Path) -> Result<(), PosterError> {
        let bytes = self.encode()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("poster.tmp");
        {
            let mut file = File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

fn as_array(bytes: &[u8]) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    out.copy_from_slice(bytes);
    Some(out)
}

fn checked_pixel_bytes(width: u32, height: u32) -> Result<usize, PosterError> {
    if width == 0 || height == 0 {
        return Err(PosterError::ZeroSize);
    }
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(PosterError::DimensionsTooLarge { width, height });
    }
    let Some(pixels) = (width as usize).checked_mul(height as usize) else {
        return Err(PosterError::DimensionsTooLarge { width, height });
    };
    let Some(bytes) = pixels.checked_mul(4) else {
        return Err(PosterError::DimensionsTooLarge { width, height });
    };
    if bytes > MAX_PIXEL_BYTES {
        return Err(PosterError::DimensionsTooLarge { width, height });
    }
    Ok(bytes)
}

/// Cache key for a video file from its absolute path, size and mtime. The
/// renderer and the supervisor must derive the same file name, so the rule
/// lives next to the poster format instead of in either binary.
pub fn video_key(video: &Path) -> std::io::Result<String> {
    let absolute = if video.is_absolute() {
        video.to_path_buf()
    } else {
        std::env::current_dir()?.join(video)
    };
    let metadata = fs::metadata(&absolute)?;
    let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
    Ok(key(&absolute, metadata.len(), modified))
}

/// Cache key for (absolute path, size, mtime): FNV-1a 128, lowercase hex.
pub fn key(path: &Path, size: u64, mtime: SystemTime) -> String {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

    let mut hash = OFFSET;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u128::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
    };
    feed(path.as_os_str().as_encoded_bytes());
    feed(&[0]);
    feed(&size.to_le_bytes());
    let (secs, nanos) = match mtime.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs(), d.subsec_nanos()),
        Err(_) => (0, 0),
    };
    feed(&secs.to_le_bytes());
    feed(&nanos.to_le_bytes());
    format!("{hash:032x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn poster(w: u32, h: u32) -> Poster {
        Poster::new(w, h, vec![0x80; (w as usize) * (h as usize) * 4]).expect("valid poster")
    }

    #[test]
    fn round_trip_preserves_dimensions_and_pixels() {
        let p = poster(3, 2);
        let bytes = p.encode().expect("encode");
        assert_eq!(&bytes[..4], b"QGP1");
        assert_eq!(Poster::decode(&bytes).expect("decode"), p);
    }

    #[test]
    fn a_640_wide_16_9_poster_round_trips() {
        let p = poster(640, 360);
        let bytes = p.encode().expect("encode");
        assert_eq!(bytes.len(), 4 + 4 + 4 + 640 * 360 * 4);
        assert_eq!(Poster::decode(&bytes).expect("decode"), p);
    }

    #[test]
    fn zero_dimensions_are_rejected() {
        assert!(matches!(
            Poster::new(0, 10, Vec::new()),
            Err(PosterError::ZeroSize)
        ));
        assert!(matches!(
            Poster::new(10, 0, Vec::new()),
            Err(PosterError::ZeroSize)
        ));
    }

    #[test]
    fn pixel_buffer_must_match_dimensions_exactly() {
        assert!(matches!(
            Poster::new(2, 2, vec![0; 15]),
            Err(PosterError::SizeMismatch { .. })
        ));
        assert!(matches!(
            Poster::new(2, 2, vec![0; 17]),
            Err(PosterError::SizeMismatch { .. })
        ));
    }

    #[test]
    fn absurd_dimensions_are_rejected_before_allocating() {
        let huge = Poster::new(100_000, 100_000, Vec::new());
        assert!(matches!(huge, Err(PosterError::DimensionsTooLarge { .. })));
        // a small file claiming a huge size must not be accepted
        let mut bytes = b"QGP1".to_vec();
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(Poster::decode(&bytes).is_err());
    }

    #[test]
    fn bad_magic_is_rejected() {
        let mut bytes = poster(1, 1).encode().expect("encode");
        bytes[0] = b'X';
        assert!(matches!(Poster::decode(&bytes), Err(PosterError::BadMagic)));
    }

    #[test]
    fn short_and_truncated_files_are_rejected() {
        assert!(matches!(Poster::decode(b""), Err(PosterError::TooShort(_))));
        assert!(matches!(
            Poster::decode(b"QGP"),
            Err(PosterError::TooShort(_))
        ));
        let bytes = poster(4, 4).encode().expect("encode");
        for cut in [4usize, 8, 12, bytes.len() - 1] {
            assert!(
                matches!(Poster::decode(&bytes[..cut]), Err(PosterError::TooShort(_))),
                "cut at {cut} must be TooShort"
            );
        }
    }

    #[test]
    fn a_file_with_trailing_garbage_is_rejected() {
        let mut bytes = poster(2, 2).encode().expect("encode");
        bytes.push(0);
        assert!(matches!(
            Poster::decode(&bytes),
            Err(PosterError::SizeMismatch { .. })
        ));
    }

    #[test]
    fn writes_atomically_and_reads_back() {
        let d = tempfile::tempdir().expect("tempdir");
        let path = d.path().join("posters/a.poster");
        let p = poster(5, 3);
        p.write_atomic(&path).expect("write");
        assert_eq!(Poster::read(&path).expect("read"), p);
        assert!(
            !path.with_extension("poster.tmp").exists(),
            "temp file must be gone"
        );
    }

    #[test]
    fn corrupt_file_on_disk_is_an_error_not_a_panic() {
        let d = tempfile::tempdir().expect("tempdir");
        let path = d.path().join("bad.poster");
        std::fs::write(&path, b"QGP1\xff\xff").expect("write");
        assert!(Poster::read(&path).is_err());
        assert!(Poster::read(&d.path().join("missing.poster")).is_err());
    }

    #[test]
    fn key_is_stable_and_hex() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let a = key(std::path::Path::new("/v/a.mp4"), 1024, t);
        let b = key(std::path::Path::new("/v/a.mp4"), 1024, t);
        assert_eq!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn key_changes_when_mtime_or_size_changes() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let later = t + Duration::from_secs(1);
        let base = key(std::path::Path::new("/v/a.mp4"), 1024, t);
        assert_ne!(base, key(std::path::Path::new("/v/a.mp4"), 1025, t));
        assert_ne!(base, key(std::path::Path::new("/v/a.mp4"), 1024, later));
        assert_ne!(base, key(std::path::Path::new("/v/b.mp4"), 1024, t));
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_bytes_are_rejected_without_panicking(bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..4096)) {
            let _result = std::hint::black_box(Poster::decode(&bytes));
        }

        #[test]
        fn valid_posters_round_trip(w in 1u32..64, h in 1u32..64) {
            let p = Poster::new(w, h, vec![0x5a; (w as usize) * (h as usize) * 4]).expect("valid");
            let bytes = p.encode().expect("encode");
            proptest::prop_assert_eq!(Poster::decode(&bytes).expect("decode"), p);
        }
    }

    #[test]
    fn video_key_is_stable_and_follows_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a.mp4");
        fs::write(&path, b"one").expect("write");
        let first = video_key(&path).expect("key");
        assert_eq!(first, video_key(&path).expect("key"));
        assert_eq!(first.len(), 32);
        fs::write(&path, b"two, longer").expect("write");
        assert_ne!(first, video_key(&path).expect("key"));
        assert!(video_key(&dir.path().join("missing.mp4")).is_err());
    }
}
