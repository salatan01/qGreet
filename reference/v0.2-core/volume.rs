//! Set the default sink volume with wpctl. PipeWire may not be up yet right
//! after login, so this retries, never blocks forever, and verifies by reading
//! the volume back.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Opts {
    pub wpctl: String,
    pub percent: u8,
    pub unmute: bool,
    pub max_attempts: u32,
    pub retry: Duration,
    pub cmd_timeout: Duration,
}

impl Opts {
    pub fn new(wpctl: &str, percent: u8, unmute: bool) -> Self {
        Opts {
            wpctl: wpctl.to_string(),
            percent: percent.min(100),
            unmute,
            max_attempts: 12,
            retry: Duration::from_millis(500),
            cmd_timeout: Duration::from_secs(3),
        }
    }
}

const SINK: &str = "@DEFAULT_AUDIO_SINK@";

/// Run a command, killing it if it exceeds `timeout`. Returns (success, stdout).
fn run(cmd: &str, args: &[&str], timeout: Duration) -> Result<(bool, String), String> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run {cmd}: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                if let Some(mut so) = child.stdout.take() {
                    let _ = so.read_to_string(&mut out);
                }
                return Ok((status.success(), out));
            }
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{cmd} timed out"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(15)),
            Err(e) => return Err(format!("wait failed: {e}")),
        }
    }
}

/// Parses `Volume: 0.30` / `Volume: 0.30 [MUTED]`. Returns (fraction, muted).
pub fn parse_get_volume(s: &str) -> Option<(f64, bool)> {
    let rest = s.trim().strip_prefix("Volume:")?.trim();
    let mut parts = rest.split_whitespace();
    let v: f64 = parts.next()?.parse().ok()?;
    Some((v, rest.contains("[MUTED]")))
}

fn attempt(o: &Opts) -> Result<(), String> {
    let pct = format!("{}%", o.percent);
    // -l 1.0 caps at 100% so a bad value can never boost
    let (ok, _) = run(&o.wpctl, &["set-volume", "-l", "1.0", SINK, &pct], o.cmd_timeout)?;
    if !ok {
        return Err("set-volume failed".into());
    }
    if o.unmute {
        let (ok, _) = run(&o.wpctl, &["set-mute", SINK, "0"], o.cmd_timeout)?;
        if !ok {
            return Err("set-mute failed".into());
        }
    }
    let (ok, out) = run(&o.wpctl, &["get-volume", SINK], o.cmd_timeout)?;
    if !ok {
        return Err("get-volume failed".into());
    }
    let (v, muted) = parse_get_volume(&out).ok_or_else(|| format!("unparseable get-volume output: {out:?}"))?;
    if (v - f64::from(o.percent) / 100.0).abs() > 0.015 {
        return Err(format!("volume reads {v}, wanted {}", f64::from(o.percent) / 100.0));
    }
    if o.unmute && muted {
        return Err("still muted".into());
    }
    Ok(())
}

pub fn apply(o: &Opts) -> Result<(), String> {
    let mut last = String::new();
    for i in 0..o.max_attempts {
        match attempt(o) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = e;
                if i + 1 < o.max_attempts {
                    std::thread::sleep(o.retry);
                }
            }
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parses_wpctl_output() {
        assert_eq!(parse_get_volume("Volume: 0.30\n"), Some((0.30, false)));
        assert_eq!(parse_get_volume("Volume: 0.50 [MUTED]"), Some((0.50, true)));
        assert_eq!(parse_get_volume("garbage"), None);
        assert_eq!(parse_get_volume("Volume: abc"), None);
    }

    /// A fake wpctl backed by a state file, optionally failing the first N calls.
    fn fake_wpctl(dir: &std::path::Path, fail_first: u32) -> String {
        let script = format!(
            r#"#!/bin/sh
state="{d}/state"; count="{d}/count"
n=$(cat "$count" 2>/dev/null || echo 0)
n=$((n+1)); echo $n > "$count"
if [ "$n" -le {f} ]; then exit 1; fi
case "$1" in
  set-volume) v=$(echo "$5" | tr -d '%'); echo "$v" > "$state" ;;
  set-mute) echo 0 > "{d}/mute" ;;
  get-volume) v=$(cat "$state"); m=$(cat "{d}/mute" 2>/dev/null || echo 0)
     printf 'Volume: %s' "$(awk "BEGIN{{printf \"%.2f\", $v/100}}")"
     [ "$m" = "1" ] && printf ' [MUTED]'; echo ;;
esac
"#,
            d = dir.display(),
            f = fail_first
        );
        let p = dir.join("wpctl");
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.display().to_string()
    }

    fn fast(w: &str, pct: u8) -> Opts {
        Opts { retry: Duration::from_millis(10), ..Opts::new(w, pct, true) }
    }

    #[test]
    fn sets_and_verifies() {
        let d = tempfile::tempdir().unwrap();
        let w = fake_wpctl(d.path(), 0);
        assert_eq!(apply(&fast(&w, 30)), Ok(()));
        assert_eq!(std::fs::read_to_string(d.path().join("state")).unwrap().trim(), "30");
    }

    #[test]
    fn retries_until_pipewire_is_up() {
        let d = tempfile::tempdir().unwrap();
        let w = fake_wpctl(d.path(), 4); // first 4 wpctl calls fail
        assert_eq!(apply(&fast(&w, 45)), Ok(()));
    }

    #[test]
    fn gives_up_after_max_attempts() {
        let d = tempfile::tempdir().unwrap();
        let w = fake_wpctl(d.path(), 10_000);
        let o = Opts { max_attempts: 3, ..fast(&w, 30) };
        assert!(apply(&o).is_err());
    }

    #[test]
    fn missing_binary_is_an_error_not_a_panic() {
        let o = Opts { max_attempts: 2, ..fast("/no/such/wpctl", 30) };
        assert!(apply(&o).is_err());
    }

    #[test]
    fn hung_command_is_killed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("wpctl");
        std::fs::write(&p, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let o = Opts {
            max_attempts: 1,
            cmd_timeout: Duration::from_millis(200),
            ..fast(p.to_str().unwrap(), 30)
        };
        let t = Instant::now();
        assert!(apply(&o).is_err());
        assert!(t.elapsed() < Duration::from_secs(5));
    }
}
