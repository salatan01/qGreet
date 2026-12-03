//! Command-line parsing (`PROTOCOL.md`: `qgreet-render [--ipc-fd N] [--windowed]
//! [--poster PATH] [--cache-dir DIR] [--video PATH]... [--loops N]`).
//!
//! Unknown flags are logged and ignored, and a missing value falls back to the
//! default: a bad argument must never stop the greeter from drawing.

use std::path::PathBuf;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Args {
    /// Inherited supervisor socket; `None` means standalone mode.
    pub ipc_fd: Option<i32>,
    /// Create an `xdg_toplevel` instead of a layer-shell overlay.
    pub windowed: bool,
    /// Pre-captured first frame for the video that is about to play.
    pub poster: Option<PathBuf>,
    /// Where newly captured posters are written.
    pub cache_dir: Option<PathBuf>,
    /// Standalone-mode playlist, played in order.
    pub videos: Vec<PathBuf>,
    /// The video the supervisor will `play` first. The renderer starts loading
    /// it immediately, in parallel with Wayland setup, so the first frame does
    /// not wait for the supervisor's round trip.
    pub first_video: Option<PathBuf>,
    /// Loop count for standalone playback and `--first-video` (0 = forever).
    pub loops: u32,
    /// Dev/evidence only: draw the video with no card at all, so a test can
    /// compare against the untouched video. Ignored with `--ipc-fd`.
    pub no_ui: bool,
    /// Dev/evidence only: standalone `blur:false` (the supervisor owns the real
    /// value). Ignored with `--ipc-fd`.
    pub no_blur: bool,
    /// Dev/evidence only: standalone `showTitle:false` for a no-title baseline.
    /// Ignored with `--ipc-fd`.
    pub no_title: bool,
    /// Dev/evidence only: read the default framebuffer alpha after every frame
    /// and log any non-opaque pixel. Works in IPC mode too (the supervisor
    /// inherits `QGREET_ALPHA_CHECK=1`).
    pub alpha_check: bool,
}

impl Args {
    pub fn parse(arguments: impl IntoIterator<Item = String>) -> Self {
        let arguments: Vec<String> = arguments.into_iter().collect();
        let mut args = Self::default();
        let mut index = 0;
        while let Some(argument) = arguments.get(index) {
            match argument.as_str() {
                "--windowed" => {
                    args.windowed = true;
                    index += 1;
                }
                "--ipc-fd" => {
                    if let Some(value) = take_value(&arguments, index, "--ipc-fd") {
                        match value.parse::<i32>() {
                            Ok(fd) if fd >= 0 => args.ipc_fd = Some(fd),
                            _ => tracing::warn!(%value, "ignoring non-numeric --ipc-fd"),
                        }
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
                "--poster" => {
                    if let Some(value) = take_path(&arguments, index, "--poster") {
                        args.poster = Some(value);
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
                "--cache-dir" => {
                    if let Some(value) = take_path(&arguments, index, "--cache-dir") {
                        args.cache_dir = Some(value);
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
                "--video" => {
                    if let Some(value) = take_path(&arguments, index, "--video") {
                        args.videos.push(value);
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
                "--first-video" => {
                    if let Some(value) = take_path(&arguments, index, "--first-video") {
                        args.first_video = Some(value);
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
                "--loops" => {
                    if let Some(value) = take_value(&arguments, index, "--loops") {
                        match value.parse::<u32>() {
                            Ok(loops) => args.loops = loops,
                            Err(_) => tracing::warn!(%value, "ignoring non-numeric --loops"),
                        }
                        index += 2;
                    } else {
                        index += 1;
                    }
                }
                "--no-ui" => {
                    args.no_ui = true;
                    index += 1;
                }
                "--no-blur" => {
                    args.no_blur = true;
                    index += 1;
                }
                "--no-title" => {
                    args.no_title = true;
                    index += 1;
                }
                "--alpha-check" => {
                    args.alpha_check = true;
                    index += 1;
                }
                other => {
                    tracing::warn!(argument = other, "ignoring unknown argument");
                    index += 1;
                }
            }
        }
        args
    }
}

fn take_value<'a>(arguments: &'a [String], index: usize, flag: &str) -> Option<&'a str> {
    match arguments.get(index + 1) {
        Some(value) if !value.starts_with("--") => Some(value.as_str()),
        _ => {
            tracing::warn!(flag, "missing value; using the default");
            None
        }
    }
}

fn take_path(arguments: &[String], index: usize, flag: &str) -> Option<PathBuf> {
    take_value(arguments, index, flag).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::Args;
    use std::path::PathBuf;

    fn parse(items: &[&str]) -> Args {
        Args::parse(items.iter().map(|s| (*s).to_string()))
    }

    #[test]
    fn parses_the_documented_flags() {
        let args = parse(&[
            "--ipc-fd",
            "7",
            "--windowed",
            "--poster",
            "/p",
            "--cache-dir",
            "/c",
            "--video",
            "/a.mp4",
            "--video",
            "/b.mp4",
            "--loops",
            "3",
        ]);
        assert_eq!(args.ipc_fd, Some(7));
        assert!(args.windowed);
        assert_eq!(args.poster, Some(PathBuf::from("/p")));
        assert_eq!(args.cache_dir, Some(PathBuf::from("/c")));
        assert_eq!(
            args.videos,
            vec![PathBuf::from("/a.mp4"), PathBuf::from("/b.mp4")]
        );
        assert_eq!(args.loops, 3);
    }

    #[test]
    fn missing_values_and_unknown_flags_are_ignored() {
        let args = parse(&["--ipc-fd", "--windowed", "--wat", "--loops", "x"]);
        assert_eq!(args.ipc_fd, None, "--windowed is not a number");
        assert!(args.windowed);
        assert_eq!(args.loops, 0, "a non-numeric loop count keeps the default");
        assert!(args.videos.is_empty());
    }

    #[test]
    fn the_dev_visual_flags_are_opt_in() {
        let plain = parse(&["--video", "/a.mp4"]);
        assert!(!plain.no_ui);
        assert!(!plain.no_blur);
        assert!(!plain.no_title);
        assert!(!plain.alpha_check);
        let dev = parse(&["--no-ui", "--no-blur", "--no-title", "--alpha-check"]);
        assert!(dev.no_ui);
        assert!(dev.no_blur);
        assert!(dev.no_title);
        assert!(dev.alpha_check);
    }

    #[test]
    fn a_negative_fd_is_rejected() {
        let args = parse(&["--ipc-fd", "-1"]);
        assert_eq!(args.ipc_fd, None);
    }
}
