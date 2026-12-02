//! Safe, bounded volume adjustment through `wpctl` with read-back verification.

use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_RETRY: Duration = Duration::from_millis(500);
const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const SINK: &str = "@DEFAULT_AUDIO_SINK@";

#[derive(Debug, Clone)]
pub struct VolumeOpts {
    pub wpctl: String,
    pub percent: u8,
    pub unmute: bool,
    pub max_attempts: u32,
    pub retry: Duration,
    pub command_timeout: Duration,
    pub dry_run: bool,
}

impl VolumeOpts {
    pub fn new(wpctl: impl Into<String>, percent: u8, unmute: bool) -> Self {
        Self {
            wpctl: wpctl.into(),
            percent: percent.min(100),
            unmute,
            max_attempts: 120,
            retry: DEFAULT_RETRY,
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
            dry_run: false,
        }
    }

    /// Read the test/development overrides without mutating the process environment.
    pub fn from_process(percent: u8, unmute: bool) -> Self {
        Self::from_lookup(percent, unmute, |name| std::env::var(name).ok())
    }

    fn from_lookup(percent: u8, unmute: bool, lookup: impl Fn(&str) -> Option<String>) -> Self {
        let wpctl = lookup("QGREET_WPCTL")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "wpctl".into());
        let mut opts = Self::new(wpctl, percent, unmute);
        opts.dry_run = lookup("QGREET_DRY_VOLUME").as_deref() == Some("1");
        opts
    }
}

#[derive(Debug, thiserror::Error)]
pub enum VolumeError {
    #[error("wpctl command failed: {0}")]
    Command(String),
    #[error("wpctl did not verify requested volume: {0}")]
    Verification(String),
}

/// Parse `Volume: 0.30` / `Volume: 0.30 [MUTED]`.
pub fn parse_get_volume(text: &str) -> Option<(f64, bool)> {
    let rest = text.trim().strip_prefix("Volume:")?.trim();
    let value = rest.split_whitespace().next()?.parse::<f64>().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some((value, rest.contains("[MUTED]")))
}

fn spawn(command: &str, args: &[&str]) -> Result<std::process::Child, String> {
    // A script passed via QGREET_WPCTL (dev fakes) can briefly return ETXTBSY when
    // another process still holds it open for writing. A real wpctl is ELF and never
    // hits this, but retrying a few times makes the dev override reliable.
    let mut last_error = format!("cannot start {command}");
    for attempt in 0..3 {
        match Command::new(command)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => return Ok(child),
            Err(error) => {
                let busy = error.kind() == std::io::ErrorKind::ExecutableFileBusy;
                last_error = format!("cannot start {command}: {error}");
                if !busy || attempt == 2 {
                    return Err(last_error);
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    Err(last_error)
}

fn run(command: &str, args: &[&str], timeout: Duration) -> Result<(bool, String), String> {
    let mut child = spawn(command, args)?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut output = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    stdout
                        .read_to_string(&mut output)
                        .map_err(|error| format!("read {command} output: {error}"))?;
                }
                return Ok((status.success(), output));
            }
            Ok(None) if started.elapsed() >= timeout => {
                child
                    .kill()
                    .map_err(|error| format!("kill timed-out {command}: {error}"))?;
                let _status = child.wait();
                return Err(format!("{command} timed out after {timeout:?}"));
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                let _kill_status = child.kill();
                let _wait_status = child.wait();
                return Err(format!("wait for {command}: {error}"));
            }
        }
    }
}

fn attempt(opts: &VolumeOpts) -> Result<(), VolumeError> {
    let percent = format!("{}%", opts.percent.min(100));
    let (success, _) = run(
        &opts.wpctl,
        &["set-volume", "-l", "1.0", SINK, percent.as_str()],
        opts.command_timeout,
    )
    .map_err(VolumeError::Command)?;
    if !success {
        return Err(VolumeError::Command("set-volume returned failure".into()));
    }
    if opts.unmute {
        let (success, _) = run(&opts.wpctl, &["set-mute", SINK, "0"], opts.command_timeout)
            .map_err(VolumeError::Command)?;
        if !success {
            return Err(VolumeError::Command("set-mute returned failure".into()));
        }
    }
    let (success, output) = run(&opts.wpctl, &["get-volume", SINK], opts.command_timeout)
        .map_err(VolumeError::Command)?;
    if !success {
        return Err(VolumeError::Command("get-volume returned failure".into()));
    }
    let (actual, muted) = parse_get_volume(&output)
        .ok_or_else(|| VolumeError::Verification(format!("unparseable output: {output:?}")))?;
    let expected = f64::from(opts.percent.min(100)) / 100.0;
    if (actual - expected).abs() > 0.015 {
        return Err(VolumeError::Verification(format!(
            "read {actual:.3}, wanted {expected:.3}"
        )));
    }
    if opts.unmute && muted {
        return Err(VolumeError::Verification("sink remains muted".into()));
    }
    Ok(())
}

/// Apply and verify volume; retries are bounded, each external command is timed out.
/// Dry-run logs intent and never spawns `wpctl`.
pub fn apply(opts: &VolumeOpts) -> Result<(), VolumeError> {
    if opts.dry_run {
        tracing::info!(
            percent = opts.percent.min(100),
            unmute = opts.unmute,
            "dry-run: would set audio volume"
        );
        return Ok(());
    }
    let mut last_error = VolumeError::Command("no attempts configured".into());
    for attempt_index in 0..opts.max_attempts {
        match attempt(opts) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = error;
                if attempt_index.saturating_add(1) < opts.max_attempts {
                    thread::sleep(opts.retry);
                }
            }
        }
    }
    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::{VolumeOpts, apply, parse_get_volume};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    /// Writing a shell script and exec'ing it from several test threads at once can
    /// make exec fail with ETXTBSY (another thread's child inherited the write fd).
    /// Serialising the script/spawn tests removes that test-only race.
    static SPAWN_LOCK: Mutex<()> = Mutex::new(());

    fn serial() -> MutexGuard<'static, ()> {
        SPAWN_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn fake_wpctl(dir: &Path, fail_first: u32) -> PathBuf {
        let script = format!(
            "#!/bin/sh\n\
             count='{dir}/count'\n\
             n=$(cat \"$count\" 2>/dev/null || echo 0)\n\
             n=$((n+1)); echo $n > \"$count\"\n\
             echo \"$1\" >> '{dir}/calls'\n\
             if [ \"$n\" -le {fail_first} ]; then exit 1; fi\n\
             case \"$1\" in\n\
               set-volume) echo \"$5\" | tr -d '%' > '{dir}/state' ;;\n\
               set-mute) echo \"$3\" > '{dir}/mute' ;;\n\
               get-volume) v=$(cat '{dir}/state' 2>/dev/null || echo 0);\n\
                 awk \"BEGIN {{ printf \\\"Volume: %.2f\\n\\\", $v/100 }}\" ;;\n\
             esac\n",
            dir = dir.display(),
            fail_first = fail_first
        );
        let path = dir.join("wpctl");
        std::fs::write(&path, script).expect("write fake wpctl");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake wpctl");
        path
    }

    fn opts(path: &Path, percent: u8) -> VolumeOpts {
        let mut options = VolumeOpts::new(path.to_string_lossy().into_owned(), percent, true);
        options.max_attempts = 3;
        options.retry = Duration::from_millis(5);
        options.command_timeout = Duration::from_millis(500);
        options
    }

    #[test]
    fn parses_wpctl_get_volume_output() {
        assert_eq!(parse_get_volume("Volume: 0.30\n"), Some((0.30, false)));
        assert_eq!(parse_get_volume("Volume: 0.50 [MUTED]"), Some((0.50, true)));
        assert_eq!(parse_get_volume("Volume: 1.00"), Some((1.0, false)));
        assert_eq!(parse_get_volume("invalid"), None);
        assert_eq!(parse_get_volume("Volume: n/a"), None);
        assert_eq!(parse_get_volume("Volume: -0.2"), None);
    }

    #[test]
    fn applies_volume_and_unmutes_only_after_readback() {
        let _guard = serial();
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = fake_wpctl(dir.path(), 0);
        apply(&opts(&binary, 30)).expect("apply");
        let state = std::fs::read_to_string(dir.path().join("state")).expect("state");
        assert_eq!(state.trim(), "30");
        let mute = std::fs::read_to_string(dir.path().join("mute")).expect("mute");
        assert_eq!(mute.trim(), "0");
    }

    #[test]
    fn unmute_false_never_calls_set_mute() {
        let _guard = serial();
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = fake_wpctl(dir.path(), 0);
        let mut options = opts(&binary, 45);
        options.unmute = false;
        apply(&options).expect("apply");
        assert!(!dir.path().join("mute").exists());
    }

    #[test]
    fn retries_a_transient_command_failure() {
        let _guard = serial();
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = fake_wpctl(dir.path(), 2);
        let options = opts(&binary, 45);
        apply(&options).expect("retry succeeds");
        let state = std::fs::read_to_string(dir.path().join("state")).expect("state");
        assert_eq!(state.trim(), "45");
    }

    #[test]
    fn a_readback_mismatch_is_an_error() {
        let _guard = serial();
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = dir.path().join("wpctl");
        std::fs::write(
            &binary,
            "#!/bin/sh\ncase \"$1\" in get-volume) echo 'Volume: 0.01';; esac\nexit 0\n",
        )
        .expect("write script");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut options = opts(&binary, 30);
        options.max_attempts = 1;
        assert!(apply(&options).is_err());
    }

    #[test]
    fn dry_run_does_not_spawn_wpctl() {
        let _guard = serial();
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("called");
        let binary = dir.path().join("wpctl");
        std::fs::write(
            &binary,
            format!("#!/bin/sh\ntouch '{}'\nexit 99\n", marker.display()),
        )
        .expect("write script");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut options = opts(&binary, 30);
        options.dry_run = true;
        apply(&options).expect("dry run succeeds");
        assert!(!marker.exists());
    }

    #[test]
    fn a_timed_out_command_is_killed_within_the_bound() {
        let _guard = serial();
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = dir.path().join("wpctl");
        std::fs::write(&binary, "#!/bin/sh\nsleep 30\n").expect("write script");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut options = opts(&binary, 30);
        options.max_attempts = 1;
        options.command_timeout = Duration::from_millis(100);
        let started = Instant::now();
        assert!(apply(&options).is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn process_overrides_are_read_from_the_environment_lookup() {
        let options = VolumeOpts::from_lookup(120, true, |name| match name {
            "QGREET_WPCTL" => Some("/fake/wpctl".into()),
            "QGREET_DRY_VOLUME" => Some("1".into()),
            _ => None,
        });
        assert_eq!(options.wpctl, "/fake/wpctl");
        assert!(options.dry_run);
        assert_eq!(options.percent, 100, "percent is clamped to 0..=100");

        let defaults = VolumeOpts::from_lookup(30, true, |_| Some(String::new()));
        assert_eq!(defaults.wpctl, "wpctl");
        assert!(!defaults.dry_run);
    }
}
