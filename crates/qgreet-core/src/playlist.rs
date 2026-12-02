//! Playlist policies: shuffle bag (`random`), sorted `sequential`, and `fixed`.

use crate::history::History;
use std::collections::{BTreeSet, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Random,
    Sequential,
    Fixed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    files: Vec<String>,
    played: BTreeSet<String>,
    bad: HashSet<String>,
    bag: Vec<String>,
    index: Option<usize>,
    last: Option<String>,
    current: Option<String>,
    pending: Option<String>,
    source_key: String,
    mode: Mode,
    fixed_file: Option<String>,
}

impl Playlist {
    pub fn new(files: Vec<String>, mode: Mode, fixed_file: Option<String>) -> Self {
        let mut files = files;
        files.sort();
        files.dedup();
        Self {
            files,
            played: BTreeSet::new(),
            bad: HashSet::new(),
            bag: Vec::new(),
            index: None,
            last: None,
            current: None,
            pending: None,
            source_key: String::new(),
            mode,
            fixed_file,
        }
    }

    pub fn set_mode(&mut self, mode: Mode, fixed_file: Option<String>) {
        self.mode = mode;
        self.fixed_file = fixed_file;
    }

    pub fn files(&self) -> &[String] {
        &self.files
    }
    pub fn played(&self) -> &BTreeSet<String> {
        &self.played
    }
    pub fn last(&self) -> Option<&str> {
        self.last.as_deref()
    }
    pub fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }

    pub fn has_available(&self) -> bool {
        self.files.iter().any(|file| !self.bad.contains(file))
    }

    pub fn restore(&mut self, history: &History, source_key: &str) {
        if history.source_key != source_key {
            self.played.clear();
            self.last = None;
            self.pending = None;
        } else {
            let present: HashSet<&str> = self.files.iter().map(String::as_str).collect();
            self.played = history
                .played
                .iter()
                .filter(|path| present.contains(path.as_str()))
                .cloned()
                .collect();
            self.last = history
                .last
                .clone()
                .filter(|path| present.contains(path.as_str()));
            self.pending = history
                .pending
                .clone()
                .filter(|path| present.contains(path.as_str()) && !self.played.contains(path));
        }
        self.source_key = source_key.to_owned();
        self.bag.clear();
        self.index = None;
        self.current = None;
    }

    pub fn history(&self, source_key: &str) -> History {
        History {
            source_key: source_key.to_owned(),
            played: self.played.clone(),
            last: self.last.clone(),
            pending: self.pending.clone(),
        }
    }

    fn pick(&mut self, path: String) -> String {
        self.current = Some(path.clone());
        self.last = Some(path.clone());
        if self.mode == Mode::Random {
            self.played.insert(path.clone());
        }
        path
    }

    fn available(&self) -> Vec<String> {
        self.files
            .iter()
            .filter(|path| !self.bad.contains(*path))
            .cloned()
            .collect()
    }

    fn pick_fixed(&mut self) -> Option<String> {
        let available = self.available();
        let path = self
            .fixed_file
            .as_ref()
            .filter(|fixed| available.contains(fixed))
            .cloned()
            .or_else(|| available.first().cloned());
        path.map(|path| self.pick(path))
    }

    fn fresh_bag(&mut self, rng: &mut fastrand::Rng) -> Option<String> {
        let available = self.available();
        if available.is_empty() {
            self.bag.clear();
            self.index = None;
            return None;
        }
        let mut remaining: Vec<String> = available
            .iter()
            .filter(|path| !self.played.contains(*path))
            .cloned()
            .collect();
        if remaining.is_empty() {
            self.played.clear();
            remaining = available;
        }
        rng.shuffle(&mut remaining);
        if remaining.len() > 1 && remaining.first() == self.last.as_ref() {
            remaining.swap(0, 1);
        }
        let first = remaining.first()?.clone();
        self.bag = remaining;
        self.index = Some(0);
        Some(first)
    }

    pub fn start(&mut self, rng: &mut fastrand::Rng) -> Option<String> {
        if self.mode == Mode::Fixed {
            return self.pick_fixed();
        }
        if self.mode == Mode::Sequential {
            return self.start_sequential();
        }
        if let Some(pending) = self.pending.take()
            && self.files.contains(&pending)
            && !self.bad.contains(&pending)
            && !self.played.contains(&pending)
        {
            self.bag.clear();
            self.index = None;
            return Some(self.pick(pending));
        }
        self.fresh_bag(rng).map(|path| self.pick(path))
    }

    fn start_sequential(&mut self) -> Option<String> {
        self.bag = self.available();
        self.bag.sort();
        let first = self.bag.first()?.clone();
        self.index = Some(0);
        Some(self.pick(first))
    }

    pub fn advance(&mut self, rng: &mut fastrand::Rng) -> Option<String> {
        match self.mode {
            Mode::Fixed => self.pick_fixed(),
            Mode::Sequential => {
                let available = self.available();
                if available.is_empty() {
                    self.current = None;
                    return None;
                }
                let next = self
                    .current
                    .as_ref()
                    .and_then(|current| available.iter().position(|path| path == current))
                    .map(|index| (index + 1) % available.len())
                    .unwrap_or(0);
                available.get(next).cloned().map(|path| self.pick(path))
            }
            Mode::Random => {
                if let Some(index) = self.index {
                    let mut next = index.saturating_add(1);
                    while let Some(path) = self.bag.get(next) {
                        if self.files.contains(path) && !self.bad.contains(path) {
                            self.index = Some(next);
                            return Some(self.pick(path.clone()));
                        }
                        next = next.saturating_add(1);
                    }
                }
                self.fresh_bag(rng).map(|path| self.pick(path))
            }
        }
    }

    pub fn mark_bad(&mut self, path: &str) {
        if !path.is_empty() {
            self.bad.insert(path.to_owned());
        }
    }

    pub fn pre_pick(&mut self, rng: &mut fastrand::Rng) -> Option<String> {
        if self.mode != Mode::Random {
            return None;
        }
        let available = self.available();
        if available.is_empty() {
            self.pending = None;
            return None;
        }
        let mut candidates: Vec<String> = available
            .iter()
            .filter(|path| !self.played.contains(*path))
            .cloned()
            .collect();
        if candidates.is_empty() {
            candidates = available;
        }
        rng.shuffle(&mut candidates);
        if candidates.len() > 1 && candidates.first() == self.last.as_ref() {
            candidates.swap(0, 1);
        }
        self.pending = candidates.first().cloned();
        self.pending.clone()
    }

    pub fn sync(&mut self, mut files: Vec<String>, rng: &mut fastrand::Rng) -> bool {
        files.sort();
        files.dedup();
        let old_current = self.current.clone();
        let present: HashSet<String> = files.iter().cloned().collect();
        self.played.retain(|path| present.contains(path));
        self.bad.retain(|path| present.contains(path));
        self.last = self.last.clone().filter(|path| present.contains(path));
        self.pending = self.pending.clone().filter(|path| present.contains(path));
        if let Some(index) = self.index {
            let head: Vec<String> = self
                .bag
                .iter()
                .take(index.saturating_add(1))
                .cloned()
                .collect();
            let mut tail: Vec<String> = self
                .bag
                .iter()
                .skip(index.saturating_add(1))
                .filter(|path| present.contains(*path) && !self.bad.contains(*path))
                .cloned()
                .collect();
            for path in &files {
                if !head.contains(path)
                    && !tail.contains(path)
                    && !self.played.contains(path)
                    && !self.bad.contains(path)
                {
                    tail.push(path.clone());
                }
            }
            rng.shuffle(&mut tail);
            self.bag = head.into_iter().chain(tail).collect();
        }
        self.files = files;
        old_current.is_some_and(|path| !self.files.contains(&path))
    }

    pub fn prune_played(&mut self) {
        let present: HashSet<&str> = self.files.iter().map(String::as_str).collect();
        self.played.retain(|path| present.contains(path.as_str()));
        self.last = self
            .last
            .clone()
            .filter(|path| present.contains(path.as_str()));
        self.pending = self
            .pending
            .clone()
            .filter(|path| present.contains(path.as_str()) && !self.played.contains(path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{load, save};
    use std::collections::HashSet;

    fn files(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("/v/v{i}.mp4")).collect()
    }

    #[test]
    fn sequential_picks_sorted_and_wraps() {
        let mut p = Playlist::new(files(3), Mode::Sequential, None);
        let mut rng = fastrand::Rng::with_seed(7);
        assert_eq!(p.start(&mut rng).as_deref(), Some("/v/v0.mp4"));
        assert_eq!(p.advance(&mut rng).as_deref(), Some("/v/v1.mp4"));
        assert_eq!(p.advance(&mut rng).as_deref(), Some("/v/v2.mp4"));
        assert_eq!(p.advance(&mut rng).as_deref(), Some("/v/v0.mp4"));
    }

    #[test]
    fn fixed_mode_repeats_configured_file() {
        let mut p = Playlist::new(files(3), Mode::Fixed, Some("/v/v2.mp4".into()));
        let mut rng = fastrand::Rng::with_seed(1);
        assert_eq!(p.start(&mut rng).as_deref(), Some("/v/v2.mp4"));
        assert_eq!(p.advance(&mut rng).as_deref(), Some("/v/v2.mp4"));
    }

    #[test]
    fn pre_pick_is_persisted_but_not_consumed_until_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.json");
        let mut p = Playlist::new(files(4), Mode::Random, None);
        let mut rng = fastrand::Rng::with_seed(17);
        p.start(&mut rng).expect("first");
        p.advance(&mut rng).expect("second");
        let before = p.played().clone();
        let pending = p.pre_pick(&mut rng).expect("pre-pick");
        assert!(!before.contains(&pending), "pre_pick must not consume it");
        assert_eq!(p.played(), &before);
        let history = p.history("source-a");
        save(&path, &history).expect("persist pending");
        let restored = load(&path).expect("history");
        let mut next = Playlist::new(files(4), Mode::Random, None);
        next.restore(&restored, "source-a");
        assert_eq!(next.start(&mut rng).as_deref(), Some(pending.as_str()));
        assert!(next.played().contains(&pending));
    }

    #[test]
    fn invalid_pending_is_ignored() {
        let mut rng = fastrand::Rng::with_seed(1);
        for pending in ["/v/gone.mp4", "/v/v0.mp4"] {
            let history = History {
                source_key: "source-a".into(),
                played: BTreeSet::from(["/v/v0.mp4".into()]),
                last: Some("/v/v0.mp4".into()),
                pending: Some(pending.into()),
            };
            let mut p = Playlist::new(files(2), Mode::Random, None);
            p.restore(&history, "source-a");
            let picked = p.start(&mut rng).expect("fallback");
            assert_ne!(picked, pending);
            assert!(p.played().contains(&picked));
        }
    }

    #[test]
    fn source_mismatch_discards_pending_and_history() {
        let history = History {
            source_key: "old".into(),
            played: BTreeSet::from(["/v/v0.mp4".into()]),
            last: Some("/v/v0.mp4".into()),
            pending: Some("/v/v1.mp4".into()),
        };
        let mut p = Playlist::new(files(2), Mode::Random, None);
        p.restore(&history, "new");
        let mut rng = fastrand::Rng::with_seed(2);
        let picked = p.start(&mut rng).expect("pick");
        assert!(p.played().contains(&picked));
    }

    #[test]
    fn every_video_once_per_cycle_many_seeds() {
        for seed in 1..=200u64 {
            let mut rng = fastrand::Rng::with_seed(seed);
            let mut p = Playlist::new(files(7), Mode::Random, None);
            let mut sequence = vec![p.start(&mut rng).expect("first")];
            for _ in 1..35 {
                sequence.push(p.advance(&mut rng).expect("next"));
            }
            for cycle in sequence.chunks(7) {
                let unique: HashSet<&String> = cycle.iter().collect();
                assert_eq!(unique.len(), 7, "seed {seed} repeated inside a cycle");
            }
        }
    }

    #[test]
    fn no_back_to_back_repeat_at_cycle_boundary() {
        for seed in 1..=300u64 {
            let mut rng = fastrand::Rng::with_seed(seed);
            let mut p = Playlist::new(files(3), Mode::Random, None);
            let mut sequence = vec![p.start(&mut rng).expect("first")];
            for _ in 1..30 {
                sequence.push(p.advance(&mut rng).expect("next"));
            }
            for pair in sequence.windows(2) {
                assert_ne!(pair.first(), pair.get(1), "seed {seed}");
            }
        }
    }

    #[test]
    fn a_single_video_repeats_forever() {
        let mut p = Playlist::new(vec!["/v/only.mp4".into()], Mode::Random, None);
        let mut rng = fastrand::Rng::with_seed(1);
        assert_eq!(p.start(&mut rng).as_deref(), Some("/v/only.mp4"));
        for _ in 0..5 {
            assert_eq!(p.advance(&mut rng).as_deref(), Some("/v/only.mp4"));
        }
    }

    #[test]
    fn an_empty_source_set_yields_none() {
        let mut p = Playlist::new(Vec::new(), Mode::Random, None);
        let mut rng = fastrand::Rng::with_seed(1);
        assert_eq!(p.start(&mut rng), None);
        assert_eq!(p.advance(&mut rng), None);
        assert_eq!(p.current(), None);
    }

    #[test]
    fn bad_files_are_skipped_and_stay_out() {
        let mut rng = fastrand::Rng::with_seed(7);
        let mut p = Playlist::new(files(4), Mode::Random, None);
        let first = p.start(&mut rng).expect("first");
        p.mark_bad(&first);
        let mut seen = HashSet::new();
        for _ in 0..12 {
            seen.insert(p.advance(&mut rng).expect("next"));
        }
        assert!(!seen.contains(&first));
        assert_eq!(seen.len(), 3);
    }

    #[test]
    fn all_bad_ends_instead_of_looping() {
        let mut rng = fastrand::Rng::with_seed(7);
        let mut p = Playlist::new(files(3), Mode::Random, None);
        let mut current = p.start(&mut rng);
        for _ in 0..3 {
            if let Some(path) = current.clone() {
                p.mark_bad(&path);
            }
            current = p.advance(&mut rng);
        }
        assert_eq!(current, None);
        assert!(!p.has_available());
    }

    #[test]
    fn a_file_added_mid_cycle_joins_without_repeating() {
        let mut rng = fastrand::Rng::with_seed(3);
        let mut p = Playlist::new(files(4), Mode::Random, None);
        let mut seen = vec![p.start(&mut rng).expect("first")];
        let mut scanned = files(4);
        scanned.push("/v/new.mp4".into());
        assert!(!p.sync(scanned, &mut rng), "current file still exists");
        for _ in 0..4 {
            seen.push(p.advance(&mut rng).expect("next"));
        }
        assert_eq!(seen.iter().collect::<HashSet<_>>().len(), 5);
        assert!(seen.iter().any(|path| path == "/v/new.mp4"));
    }

    #[test]
    fn deleting_the_current_file_is_reported_and_skipped() {
        let mut rng = fastrand::Rng::with_seed(5);
        let mut p = Playlist::new(files(4), Mode::Random, None);
        let current = p.start(&mut rng).expect("first");
        let rest: Vec<String> = files(4)
            .into_iter()
            .filter(|path| *path != current)
            .collect();
        assert!(p.sync(rest, &mut rng), "deleted current must be reported");
        for _ in 0..10 {
            assert_ne!(p.advance(&mut rng).expect("next"), current);
        }
    }

    #[test]
    fn prune_drops_vanished_history_entries() {
        let mut p = Playlist::new(
            vec!["/v/a.mp4".into(), "/v/b.mp4".into()],
            Mode::Random,
            None,
        );
        p.played = BTreeSet::from(["/v/a.mp4".into(), "/v/gone.mp4".into()]);
        p.last = Some("/v/gone.mp4".into());
        p.pending = Some("/v/gone.mp4".into());
        p.prune_played();
        assert_eq!(p.played(), &BTreeSet::from(["/v/a.mp4".to_string()]));
        assert_eq!(p.last(), None);
        assert_eq!(p.pending, None);
    }

    #[test]
    fn a_fully_played_bag_starts_a_new_cycle_without_repeating_the_last() {
        let mut rng = fastrand::Rng::with_seed(9);
        let history = History {
            source_key: "set".into(),
            played: files(3).into_iter().collect(),
            last: Some("/v/v1.mp4".into()),
            pending: None,
        };
        let mut p = Playlist::new(files(3), Mode::Random, None);
        p.restore(&history, "set");
        assert_ne!(p.start(&mut rng).as_deref(), Some("/v/v1.mp4"));
    }

    #[test]
    fn fixed_mode_falls_back_when_the_configured_file_is_missing_or_bad() {
        let mut rng = fastrand::Rng::with_seed(1);
        let mut p = Playlist::new(files(3), Mode::Fixed, Some("/v/gone.mp4".into()));
        assert_eq!(p.start(&mut rng).as_deref(), Some("/v/v0.mp4"));
        p.mark_bad("/v/v0.mp4");
        assert_eq!(p.advance(&mut rng).as_deref(), Some("/v/v1.mp4"));
    }

    #[test]
    fn pre_pick_is_none_for_sequential_and_empty_sets() {
        let mut rng = fastrand::Rng::with_seed(4);
        let mut sequential = Playlist::new(files(2), Mode::Sequential, None);
        assert_eq!(sequential.pre_pick(&mut rng), None);
        let mut empty = Playlist::new(Vec::new(), Mode::Random, None);
        assert_eq!(empty.pre_pick(&mut rng), None);
    }

    proptest::proptest! {
        #[test]
        fn random_never_repeats_before_all_files_across_disk_restarts(n in 2usize..32, seed in proptest::prelude::any::<u64>()) {
            let all = files(n);
            let mut history = History::default();
            let mut rng = fastrand::Rng::with_seed(seed);
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("history.json");
            let mut sequence = Vec::new();
            for _ in 0..n {
                let mut p = Playlist::new(all.clone(), Mode::Random, None);
                p.restore(&history, "set");
                sequence.push(p.start(&mut rng).expect("available"));
                history = p.history("set");
                save(&path, &history).expect("save");
                history = load(&path).expect("load");
            }
            proptest::prop_assert_eq!(sequence.iter().collect::<HashSet<_>>().len(), n);
        }
    }
}
