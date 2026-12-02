//! The playback state machine: scans the folder, picks videos, persists
//! history and emits `Event`s. Free of threads and stdio so it is unit-testable.

use crate::config::{Config, Env, Mode};
use crate::history;
use crate::media::{self, Entry};
use crate::playlist::Playlist;
use crate::protocol::{Command, Event};
use std::path::{Path, PathBuf};

pub struct Engine {
    cfg: Config,
    pl: Playlist,
    rng: fastrand::Rng,
    serial: u64,
    entries: Vec<Entry>,
    history_path: Option<PathBuf>,
    history_warned: bool,
}

impl Engine {
    pub fn new(cfg: Config, env: &Env, rng: fastrand::Rng) -> Self {
        // preview mode never touches the real history
        let history_path = if env.preview || cfg.mode == Mode::Fixed { None } else { Some(env.history_path()) };
        Engine { cfg, pl: Playlist::new(), rng, serial: 0, entries: Vec::new(), history_path, history_warned: false }
    }

    pub fn init(&mut self, out: &mut dyn FnMut(Event)) {
        if let Some(p) = &self.history_path {
            let h = history::load(p, &self.cfg.video_directory);
            self.pl.played = h.played;
            self.pl.last = h.last;
        }
        self.entries = media::scan(Path::new(&self.cfg.video_directory));
        self.pl.files = self.names();
        self.pl.prune_played();
        self.choose(out);
    }

    /// Returns false when the engine should shut down.
    pub fn on_command(&mut self, cmd: Command, out: &mut dyn FnMut(Event)) -> bool {
        match cmd {
            Command::Ended { serial } => {
                // stale events from a previous video are ignored
                if serial == self.serial && self.cfg.mode == Mode::Random {
                    self.choose(out);
                }
            }
            Command::Failed { serial, reason } => {
                if serial == self.serial {
                    if let Some(cur) = self.pl.current.clone() {
                        eprintln!("qgreet-core: video failed ({cur}): {reason}");
                        self.pl.mark_bad(&cur);
                    }
                    self.choose(out);
                }
            }
            Command::Rescan => self.rescan(out),
            Command::Quit => return false,
        }
        true
    }

    pub fn on_tick(&mut self, out: &mut dyn FnMut(Event)) {
        self.rescan(out);
    }

    fn names(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.name.clone()).collect()
    }

    fn rescan(&mut self, out: &mut dyn FnMut(Event)) {
        let fresh = media::scan(Path::new(&self.cfg.video_directory));
        if fresh == self.entries {
            return;
        }
        self.entries = fresh;
        let gone = self.pl.sync(self.names(), &mut self.rng);
        match self.cfg.mode {
            Mode::Fixed => {
                let prev = self.pl.current.clone();
                let want = self.pl.fixed_pick(&self.cfg.fixed_file);
                if want != prev {
                    self.publish(want, out);
                }
            }
            Mode::Random => {
                if gone || (self.pl.current.is_none() && self.pl.has_available()) {
                    self.choose(out);
                }
            }
        }
    }

    fn choose(&mut self, out: &mut dyn FnMut(Event)) {
        let name = match self.cfg.mode {
            Mode::Fixed => self.pl.fixed_pick(&self.cfg.fixed_file),
            Mode::Random if self.pl.current.is_none() => self.pl.start(&mut self.rng),
            Mode::Random => self.pl.advance(&mut self.rng),
        };
        self.publish(name, out);
    }

    fn publish(&mut self, name: Option<String>, out: &mut dyn FnMut(Event)) {
        self.serial += 1;
        let entry = name.as_ref().and_then(|n| self.entries.iter().find(|e| &e.name == n));
        match entry {
            Some(e) => {
                let loops = if self.cfg.mode == Mode::Fixed { 0 } else { self.cfg.play_count };
                let ev = Event::Play { serial: self.serial, url: e.url.clone(), name: e.name.clone(), loops };
                // Persist BEFORE announcing: a crash right after the event
                // must not be able to forget that this video was picked.
                self.save_history();
                out(ev);
            }
            None => out(Event::Idle { serial: self.serial }),
        }
    }

    fn save_history(&mut self) {
        let Some(p) = &self.history_path else { return };
        if let Err(e) = history::save(p, &self.cfg.video_directory, &self.pl.played, &self.pl.last) {
            if !self.history_warned {
                self.history_warned = true;
                eprintln!("qgreet-core: cannot save history {}: {e} (playback continues)", p.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;

    fn mp4() -> Vec<u8> {
        let mut v = vec![0, 0, 0, 0x18];
        v.extend_from_slice(b"ftypisom");
        v.extend_from_slice(&[0; 16]);
        v
    }

    struct Fixture {
        vids: tempfile::TempDir,
        state: tempfile::TempDir,
    }

    impl Fixture {
        fn new(n: usize) -> Self {
            let f = Fixture { vids: tempfile::tempdir().unwrap(), state: tempfile::tempdir().unwrap() };
            for i in 0..n {
                f.add(&format!("v{i}.mp4"));
            }
            f
        }
        fn add(&self, name: &str) {
            fs::write(self.vids.path().join(name), mp4()).unwrap();
        }
        fn env(&self) -> Env {
            Env {
                home: "/nonexistent".into(),
                xdg_state_home: Some(self.state.path().display().to_string()),
                wpctl: "wpctl".into(),
                ..Default::default()
            }
        }
        fn cfg(&self, mode: Mode) -> Config {
            let mut c = Config::defaults(&self.env());
            c.video_directory = self.vids.path().display().to_string();
            c.mode = mode;
            c
        }
        fn engine(&self, mode: Mode, seed: u64) -> Engine {
            Engine::new(self.cfg(mode), &self.env(), fastrand::Rng::with_seed(seed))
        }
    }

    fn collect(f: impl FnOnce(&mut dyn FnMut(Event))) -> Vec<Event> {
        let mut v = Vec::new();
        f(&mut |e| v.push(e));
        v
    }

    fn play(ev: &Event) -> (u64, String) {
        match ev {
            Event::Play { serial, name, .. } => (*serial, name.clone()),
            other => panic!("expected play, got {other:?}"),
        }
    }

    #[test]
    fn full_cycles_never_repeat() {
        let fx = Fixture::new(5);
        let mut e = fx.engine(Mode::Random, 1);
        let mut seq = Vec::new();
        let mut serial = {
            let ev = collect(|o| e.init(o));
            let (s, n) = play(&ev[0]);
            seq.push(n);
            s
        };
        for _ in 0..14 {
            let ev = collect(|o| {
                e.on_command(Command::Ended { serial }, o);
            });
            let (s, n) = play(&ev[0]);
            serial = s;
            seq.push(n);
        }
        for c in 0..3 {
            assert_eq!(seq[c * 5..c * 5 + 5].iter().collect::<HashSet<_>>().len(), 5, "cycle {c}: {seq:?}");
        }
    }

    #[test]
    fn stale_ended_is_ignored() {
        let fx = Fixture::new(3);
        let mut e = fx.engine(Mode::Random, 2);
        let ev = collect(|o| e.init(o));
        let (serial, _) = play(&ev[0]);
        let none = collect(|o| {
            e.on_command(Command::Ended { serial: serial + 5 }, o);
            e.on_command(Command::Ended { serial: serial - 1 }, o);
        });
        assert!(none.is_empty());
    }

    #[test]
    fn failed_video_is_skipped_for_good() {
        let fx = Fixture::new(4);
        let mut e = fx.engine(Mode::Random, 3);
        let ev = collect(|o| e.init(o));
        let (mut serial, broken) = play(&ev[0]);
        let mut seen = HashSet::new();
        let ev = collect(|o| {
            e.on_command(Command::Failed { serial, reason: "boom".into() }, o);
        });
        let (s, n) = play(&ev[0]);
        serial = s;
        seen.insert(n);
        for _ in 0..12 {
            let ev = collect(|o| {
                e.on_command(Command::Ended { serial }, o);
            });
            let (s, n) = play(&ev[0]);
            serial = s;
            seen.insert(n);
        }
        assert!(!seen.contains(&broken));
        assert_eq!(seen.len(), 3);
    }

    #[test]
    fn every_video_failing_ends_in_idle_not_a_loop() {
        let fx = Fixture::new(2);
        let mut e = fx.engine(Mode::Random, 4);
        let mut ev = collect(|o| e.init(o));
        for _ in 0..2 {
            let (serial, _) = play(&ev[0]);
            ev = collect(|o| {
                e.on_command(Command::Failed { serial, reason: "x".into() }, o);
            });
        }
        assert!(matches!(ev[0], Event::Idle { .. }));
    }

    #[test]
    fn empty_or_missing_folder_is_idle() {
        let fx = Fixture::new(0);
        let mut e = fx.engine(Mode::Random, 1);
        assert!(matches!(collect(|o| e.init(o))[0], Event::Idle { .. }));

        let mut cfg = fx.cfg(Mode::Random);
        cfg.video_directory = "/definitely/not/here".into();
        let mut e = Engine::new(cfg, &fx.env(), fastrand::Rng::with_seed(1));
        assert!(matches!(collect(|o| e.init(o))[0], Event::Idle { .. }));
    }

    #[test]
    fn history_persists_across_engine_restarts() {
        let fx = Fixture::new(6);
        let mut first = Vec::new();
        let mut e = fx.engine(Mode::Random, 10);
        let ev = collect(|o| e.init(o));
        let (mut serial, n) = play(&ev[0]);
        first.push(n);
        for _ in 0..2 {
            let ev = collect(|o| {
                e.on_command(Command::Ended { serial }, o);
            });
            let (s, n) = play(&ev[0]);
            serial = s;
            first.push(n);
        }
        // "reboot"
        let mut e2 = fx.engine(Mode::Random, 99);
        let ev = collect(|o| e2.init(o));
        let (mut serial, n) = play(&ev[0]);
        let mut rest = vec![n];
        for _ in 0..2 {
            let ev = collect(|o| {
                e2.on_command(Command::Ended { serial }, o);
            });
            let (s, n) = play(&ev[0]);
            serial = s;
            rest.push(n);
        }
        let all: HashSet<_> = first.iter().chain(rest.iter()).collect();
        assert_eq!(all.len(), 6, "{first:?} then {rest:?}");
    }

    #[test]
    fn unwritable_history_does_not_stop_playback() {
        let fx = Fixture::new(3);
        let mut env = fx.env();
        env.xdg_state_home = Some("/proc/nope".into());
        let mut e = Engine::new(fx.cfg(Mode::Random), &env, fastrand::Rng::with_seed(1));
        assert!(matches!(collect(|o| e.init(o))[0], Event::Play { .. }));
    }

    #[test]
    fn rescan_picks_up_new_files_when_idle() {
        let fx = Fixture::new(0);
        let mut e = fx.engine(Mode::Random, 1);
        assert!(matches!(collect(|o| e.init(o))[0], Event::Idle { .. }));
        fx.add("late.mp4");
        let ev = collect(|o| e.on_tick(o));
        assert_eq!(play(&ev[0]).1, "late.mp4");
    }

    #[test]
    fn rescan_without_changes_is_silent() {
        let fx = Fixture::new(2);
        let mut e = fx.engine(Mode::Random, 1);
        collect(|o| e.init(o));
        assert!(collect(|o| e.on_tick(o)).is_empty());
    }

    #[test]
    fn deleting_the_playing_file_moves_on() {
        let fx = Fixture::new(3);
        let mut e = fx.engine(Mode::Random, 1);
        let ev = collect(|o| e.init(o));
        let (_, cur) = play(&ev[0]);
        fs::remove_file(fx.vids.path().join(&cur)).unwrap();
        let ev = collect(|o| e.on_tick(o));
        assert_ne!(play(&ev[0]).1, cur);
    }

    #[test]
    fn fixed_mode_loops_forever_and_ignores_ended() {
        let fx = Fixture::new(3);
        let mut cfg = fx.cfg(Mode::Fixed);
        cfg.fixed_file = "v1.mp4".into();
        let mut e = Engine::new(cfg, &fx.env(), fastrand::Rng::with_seed(1));
        let ev = collect(|o| e.init(o));
        match &ev[0] {
            Event::Play { name, loops, serial, .. } => {
                assert_eq!(name, "v1.mp4");
                assert_eq!(*loops, 0);
                let none = collect(|o| {
                    e.on_command(Command::Ended { serial: *serial }, o);
                });
                assert!(none.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn preview_mode_never_writes_history() {
        let fx = Fixture::new(3);
        let mut env = fx.env();
        env.preview = true;
        let mut e = Engine::new(fx.cfg(Mode::Random), &env, fastrand::Rng::with_seed(1));
        collect(|o| e.init(o));
        assert!(!fx.state.path().join("qgreet/history.json").exists());
    }

    #[test]
    fn play_count_is_forwarded() {
        let fx = Fixture::new(2);
        let mut cfg = fx.cfg(Mode::Random);
        cfg.play_count = 3;
        let mut e = Engine::new(cfg, &fx.env(), fastrand::Rng::with_seed(1));
        match &collect(|o| e.init(o))[0] {
            Event::Play { loops, .. } => assert_eq!(*loops, 3),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn quit_stops_the_engine() {
        let fx = Fixture::new(1);
        let mut e = fx.engine(Mode::Random, 1);
        assert!(!e.on_command(Command::Quit, &mut |_| {}));
    }
}
