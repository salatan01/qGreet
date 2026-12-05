//! Off-thread text prewarm for startup (`docs/ARCHITECTURE.md` section 7).
//!
//! The first card run costs ~55 ms to shape and rasterise (font/swash lazy
//! init), and the clock run ~37 ms; doing that on the render thread either
//! delays the first compositor swap or stalls a presented frame. So the render
//! thread only *lists* the runs it needs ([`crate::ui::card::Card::collect_runs`])
//! and hands them to a worker thread that owns its own [`TextShaper`]. The worker
//! shapes every run, stores the rasters, and pings an eventfd the main loop
//! watches. The render thread then injects the rasters
//! ([`crate::ui::card::Card::accept_shaped`]) and only uploads them, which is
//! cheap. No presented frame ever pays the shaping cost.
//!
//! A failed thread spawn is fail-open: `new` returns `None` and the caller
//! prewarms synchronously after the first swap instead.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use crate::ui::card::{CacheKey, RunDesc};
use crate::ui::text::{Raster, TextShaper};
use crate::video::Wakeup;

/// Rasters the worker shaped: the key and text they belong to, in the order the
/// render thread asked for them.
pub(crate) type Shaped = Vec<(CacheKey, String, Raster)>;

/// A request as the worker sees it: a generation and the runs to shape.
struct Request {
    generation: u64,
    runs: Vec<RunDesc>,
}

/// The render thread's handle to the shaping worker.
pub(crate) struct TextPrewarm {
    request: Sender<Request>,
    /// The worker's latest result (generation + rasters); the eventfd only says
    /// "look here".
    done: Arc<Mutex<Option<(u64, Shaped)>>>,
    wakeup: Wakeup,
    next_generation: u64,
    /// The generation of the newest request and how many runs it asked for.
    /// A result from an older generation is dropped: a later config or scale
    /// change superseded it.
    latest: Option<(u64, usize)>,
}

impl TextPrewarm {
    /// Start the worker. `None` when the thread or its eventfd cannot be
    /// created; the caller then falls back to synchronous prewarm.
    pub(crate) fn new() -> Option<Self> {
        let (request, receiver): (Sender<Request>, Receiver<Request>) = channel();
        let wakeup = Wakeup::new().ok()?;
        let done = Arc::new(Mutex::new(None));
        let worker_done = Arc::clone(&done);
        let worker_wakeup = wakeup.clone();
        let spawned = std::thread::Builder::new()
            .name("qgreet-text-prewarm".to_owned())
            .spawn(move || {
                // Own the shaper here so it is never moved across threads; only
                // the shaped rasters travel back.
                let mut shaper = TextShaper::new();
                while let Ok(request) = receiver.recv() {
                    let shaped: Shaped = request
                        .runs
                        .iter()
                        .filter_map(|run| {
                            shaper
                                .rasterize(&run.text, run.size, run.weight)
                                .map(|raster| (run.key, run.text.clone(), raster))
                        })
                        .collect();
                    match worker_done.lock() {
                        Ok(mut slot) => *slot = Some((request.generation, shaped)),
                        // A poisoned lock means another thread panicked while
                        // holding it; skip this result rather than unwrap.
                        Err(_) => continue,
                    }
                    worker_wakeup.notify();
                }
            });
        if spawned.is_err() {
            return None;
        }
        Some(Self {
            request,
            done,
            wakeup,
            next_generation: 0,
            latest: None,
        })
    }

    /// The eventfd to watch in the main loop.
    pub(crate) fn wakeup(&self) -> &Wakeup {
        &self.wakeup
    }

    /// Ask the worker to shape `runs`. A newer request supersedes an earlier
    /// one still in flight (the worker shapes both; only the newest is used).
    pub(crate) fn request(&mut self, runs: Vec<RunDesc>) {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        let len = runs.len();
        if self.request.send(Request { generation, runs }).is_ok() {
            self.latest = Some((generation, len));
        }
    }

    /// Take the worker's newest result, if it matches the latest request, and
    /// forget the in-flight state. A superseded result is discarded.
    pub(crate) fn take(&mut self) -> Option<Shaped> {
        let (generation, shaped) = {
            let mut slot = self.done.lock().ok()?;
            slot.take()?
        };
        let (latest, _) = self.latest?;
        if generation != latest {
            // Stale: a newer request is still being shaped. Keep waiting.
            return None;
        }
        self.latest = None;
        Some(shaped)
    }
}
