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
        let wpctl = std::env::var("QGREET_WPCTL")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "wpctl".into());
        let mut opts = Self::new(wpctl, percent, unmute);
        opts.dry_run = std::env::var("QGREET_DRY_VOLUME").ok().as_deref() == Some("1");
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

fn run(command: &str, args: &[&str], timeout: Duration) -> Result<(bool, String), String> {
    let mut child = Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot start {command}: {error}"))?;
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
