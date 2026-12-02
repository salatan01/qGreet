//! No-repeat shuffle bag. A video is never picked again until every other
//! playable video has been picked once. Pure logic, no I/O.

use std::collections::{BTreeSet, HashSet};

#[derive(Debug, Default)]
pub struct Playlist {
    pub files: Vec<String>,
    /// Videos already played this cycle (this is what gets persisted).
    pub played: BTreeSet<String>,
    /// Videos that failed to play this session (never persisted).
    pub bad: HashSet<String>,
    bag: Vec<String>,
    idx: Option<usize>,
    pub last: String,
    pub current: Option<String>,
}

impl Playlist {
    pub fn new() -> Self {
        Self::default()
    }

    fn available(&self) -> Vec<String> {
        self.files.iter().filter(|n| !self.bad.contains(*n)).cloned().collect()
    }

    pub fn has_available(&self) -> bool {
        self.files.iter().any(|n| !self.bad.contains(n))
    }

    fn pick(&mut self, name: String) -> String {
        self.current = Some(name.clone());
        self.last = name.clone();
        self.played.insert(name.clone());
        name
    }

    fn clear(&mut self) -> Option<String> {
        self.current = None;
        self.bag.clear();
        self.idx = None;
        None
    }

    /// Build a fresh bag; returns its first entry or None when nothing is playable.
    fn fresh(&mut self, rng: &mut fastrand::Rng) -> Option<String> {
        let avail = self.available();
        if avail.is_empty() {
            self.bag.clear();
            self.idx = None;
            return None;
        }
        let mut rem: Vec<String> = avail.iter().filter(|n| !self.played.contains(*n)).cloned().collect();
        if rem.is_empty() {
            // cycle complete -> start over
            self.played.clear();
            rem = avail;
        }
        rng.shuffle(&mut rem);
        // never open a cycle with the video that just played
        if rem.len() > 1 && rem[0] == self.last {
            let j = rng.usize(1..rem.len());
            rem.swap(0, j);
        }
        let first = rem[0].clone();
        self.bag = rem;
        self.idx = Some(0);
        Some(first)
    }

    /// Drop history entries for files that no longer exist.
    pub fn prune_played(&mut self) {
        let present: HashSet<&String> = self.files.iter().collect();
        self.played.retain(|n| present.contains(n));
        if !present.contains(&self.last) {
            self.last.clear();
        }
    }

    /// First pick of a session.
    pub fn start(&mut self, rng: &mut fastrand::Rng) -> Option<String> {
        match self.fresh(rng) {
            Some(n) => Some(self.pick(n)),
            None => self.clear(),
        }
    }

    /// Next video, or None when nothing is playable.
    pub fn advance(&mut self, rng: &mut fastrand::Rng) -> Option<String> {
        if let Some(idx) = self.idx {
            let mut i = idx + 1;
            while i < self.bag.len()
                && (self.bad.contains(&self.bag[i]) || !self.files.contains(&self.bag[i]))
            {
                i += 1;
            }
            if i < self.bag.len() {
                self.idx = Some(i);
                let n = self.bag[i].clone();
                return Some(self.pick(n));
            }
        }
        match self.fresh(rng) {
            Some(n) => Some(self.pick(n)),
            None => self.clear(),
        }
    }

    pub fn mark_bad(&mut self, name: &str) {
        if !name.is_empty() {
            self.bad.insert(name.to_string());
        }
    }

    /// Folder contents changed. New files join the rest of the current cycle at
    /// a random position; removed files drop out. Returns true when the
    /// current video no longer exists.
    pub fn sync(&mut self, files: Vec<String>, rng: &mut fastrand::Rng) -> bool {
        self.files = files;
        let present: HashSet<&String> = self.files.iter().collect();
        self.played.retain(|n| present.contains(n));
        self.bad.retain(|n| present.contains(n));

        if let Some(idx) = self.idx {
            let idx = idx.min(self.bag.len().saturating_sub(1));
            let head: Vec<String> = self.bag.iter().take(idx + 1).cloned().collect();
            let mut in_bag: HashSet<String> = head.iter().cloned().collect();
            let mut tail: Vec<String> = self
                .bag
                .iter()
                .skip(idx + 1)
                .filter(|n| present.contains(*n) && !self.bad.contains(*n))
                .cloned()
                .collect();
            in_bag.extend(tail.iter().cloned());
            for n in &self.files {
                if !in_bag.contains(n) && !self.played.contains(n) && !self.bad.contains(n) {
                    tail.push(n.clone());
                }
            }
            rng.shuffle(&mut tail);
            self.bag = head.into_iter().chain(tail).collect();
        }

        match &self.current {
            Some(c) => !self.files.contains(c),
            None => false,
        }
    }

    /// Fixed mode: the configured file if playable, else the first playable one.
    pub fn fixed_pick(&mut self, fixed: &str) -> Option<String> {
        let avail = self.available();
        let name = if !fixed.is_empty() && avail.iter().any(|n| n == fixed) {
            Some(fixed.to_string())
        } else {
            avail.first().cloned()
        };
        match name {
            Some(n) => {
                self.current = Some(n.clone());
                Some(n)
            }
            None => self.clear(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("v{i}.mp4")).collect()
    }

    fn with_files(n: usize) -> Playlist {
        let mut p = Playlist::new();
        p.files = names(n);
        p
    }

    #[test]
    fn every_video_once_per_cycle_many_seeds() {
        for seed in 1..=200u64 {
            let mut rng = fastrand::Rng::with_seed(seed);
            let mut p = with_files(7);
            let mut seq = vec![p.start(&mut rng).unwrap()];
            for _ in 1..35 {
                seq.push(p.advance(&mut rng).unwrap());
            }
            for c in 0..5 {
                let cycle: HashSet<_> = seq[c * 7..c * 7 + 7].iter().collect();
                assert_eq!(cycle.len(), 7, "seed {seed} cycle {c}");
            }
        }
    }

    #[test]
    fn no_back_to_back_repeat_at_cycle_boundary() {
        for seed in 1..=500u64 {
            let mut rng = fastrand::Rng::with_seed(seed);
            let mut p = with_files(3);
            let mut seq = vec![p.start(&mut rng).unwrap()];
            for _ in 1..30 {
                seq.push(p.advance(&mut rng).unwrap());
            }
            for w in seq.windows(2) {
                assert_ne!(w[0], w[1], "seed {seed}");
            }
        }
    }

    #[test]
    fn history_survives_restart() {
        let mut rng = fastrand::Rng::with_seed(42);
        let mut p = with_files(6);
        let mut seen = vec![p.start(&mut rng).unwrap(), p.advance(&mut rng).unwrap(), p.advance(&mut rng).unwrap()];
        let mut p2 = with_files(6);
        p2.played = p.played.clone();
        p2.last = p.last.clone();
        p2.prune_played();
        seen.push(p2.start(&mut rng).unwrap());
        seen.push(p2.advance(&mut rng).unwrap());
        seen.push(p2.advance(&mut rng).unwrap());
        assert_eq!(seen.iter().collect::<HashSet<_>>().len(), 6);
    }

    #[test]
    fn single_video_always_that_video() {
        let mut rng = fastrand::Rng::with_seed(1);
        let mut p = Playlist::new();
        p.files = vec!["only.mp4".into()];
        assert_eq!(p.start(&mut rng).as_deref(), Some("only.mp4"));
        for _ in 0..5 {
            assert_eq!(p.advance(&mut rng).as_deref(), Some("only.mp4"));
        }
    }

    #[test]
    fn empty_folder_yields_none() {
        let mut rng = fastrand::Rng::with_seed(1);
        let mut p = Playlist::new();
        assert_eq!(p.start(&mut rng), None);
        assert_eq!(p.advance(&mut rng), None);
        assert_eq!(p.current, None);
    }

    #[test]
    fn bad_files_skipped_and_stay_out() {
        let mut rng = fastrand::Rng::with_seed(7);
        let mut p = with_files(4);
        let first = p.start(&mut rng).unwrap();
        p.mark_bad(&first);
        let mut seen = HashSet::new();
        for _ in 0..12 {
            seen.insert(p.advance(&mut rng).unwrap());
        }
        assert!(!seen.contains(&first));
        assert_eq!(seen.len(), 3);
    }

    #[test]
    fn all_bad_ends_instead_of_looping() {
        let mut rng = fastrand::Rng::with_seed(7);
        let mut p = with_files(3);
        let mut cur = p.start(&mut rng);
        for _ in 0..3 {
            if let Some(c) = &cur {
                p.mark_bad(c);
            }
            cur = p.advance(&mut rng);
        }
        assert_eq!(cur, None);
        assert!(!p.has_available());
    }

    #[test]
    fn file_added_mid_cycle_joins() {
        let mut rng = fastrand::Rng::with_seed(3);
        let mut p = with_files(4);
        let mut seen = vec![p.start(&mut rng).unwrap()];
        let mut files = names(4);
        files.push("new.mp4".into());
        p.sync(files, &mut rng);
        for _ in 0..4 {
            seen.push(p.advance(&mut rng).unwrap());
        }
        assert_eq!(seen.iter().collect::<HashSet<_>>().len(), 5);
        assert!(seen.contains(&"new.mp4".to_string()));
    }

    #[test]
    fn deleting_current_is_reported_and_skipped() {
        let mut rng = fastrand::Rng::with_seed(5);
        let mut p = with_files(4);
        let cur = p.start(&mut rng).unwrap();
        let rest: Vec<String> = names(4).into_iter().filter(|n| *n != cur).collect();
        assert!(p.sync(rest, &mut rng));
        for _ in 0..10 {
            assert_ne!(p.advance(&mut rng).unwrap(), cur);
        }
    }

    #[test]
    fn prune_drops_vanished_history() {
        let mut p = Playlist::new();
        p.files = vec!["a.mp4".into(), "b.mp4".into()];
        p.played = ["a.mp4".to_string(), "gone.mp4".to_string()].into_iter().collect();
        p.last = "gone.mp4".into();
        p.prune_played();
        assert_eq!(p.played.iter().collect::<Vec<_>>(), vec!["a.mp4"]);
        assert_eq!(p.last, "");
    }

    #[test]
    fn fully_played_history_starts_new_cycle_without_repeat() {
        let mut rng = fastrand::Rng::with_seed(9);
        let mut p = with_files(3);
        p.played = names(3).into_iter().collect();
        p.last = "v1.mp4".into();
        let n = p.start(&mut rng).unwrap();
        assert_ne!(n, "v1.mp4");
    }

    #[test]
    fn fixed_mode_picks() {
        let mut p = Playlist::new();
        p.files = vec!["a.mp4".into(), "b.mp4".into()];
        assert_eq!(p.fixed_pick("b.mp4").as_deref(), Some("b.mp4"));
        assert_eq!(p.fixed_pick("missing.mp4").as_deref(), Some("a.mp4"));
        assert_eq!(p.fixed_pick("").as_deref(), Some("a.mp4"));
        p.mark_bad("a.mp4");
        assert_eq!(p.fixed_pick("a.mp4").as_deref(), Some("b.mp4"));
        p.files.clear();
        assert_eq!(p.fixed_pick("b.mp4"), None);
    }
}
