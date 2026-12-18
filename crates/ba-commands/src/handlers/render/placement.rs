//! `render.frame --farm auto`: choose local, remote or split for one Cycles still from timings
//! this process measured, never from a guess that can lose predictably.
//!
//! Each key is one session's scene, file, camera and home Cycles backend. It holds small
//! exponentially decayed estimates, not a log, and the table holds at most [`MAX_KEYS`] keys, so
//! memory is bounded:
//!
//! - local wall time against work (output pixels × samples),
//! - the worker's own render time against work, for the backend that last rendered it,
//! - the remote run's setup (seal, staging, offer, transfer): a fixed cost, not scaled by pixels,
//! - a bounded multiplicative correction for split runs against what the others predict.
//!
//! Policy: auto never runs before a local render of the key was measured, nor for work far beyond
//! the largest one measured; with no remote history it assumes the worker is no faster than this
//! machine and pays [`COLD_OVERHEAD_MS`], so only a split of a long render can win cold. Estimates
//! lean pessimistic for leaving home: setup is the larger of its recent mean and its latest
//! value, a split's correction can never take it below the measured setup plus nothing, or below
//! home's own share, and one fast split moves the correction only part of the way. A placement
//! leaves home only when it is predicted to save both [`MIN_GAIN_FRACTION`] and [`MIN_GAIN_MS`].
//! A run that falls back to home backs off exponentially; a successful remote or split run ends
//! the back-off. One decision dispatches at most one run, and the home lane renders a fallen-back
//! unit inside that run, so nothing races or renders twice.

use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;

/// Keys kept; the least recently used is forgotten first.
pub(super) const MAX_KEYS: usize = 64;
/// Remote fixed cost assumed before one was measured: a whole remote still measured
/// 20.8-22.4 s on the reference Metal/OptiX pair (CROSS-OS-VALIDATION.md), nearly all of it setup.
pub(super) const COLD_OVERHEAD_MS: f64 = 20_000.0;
/// A placement off this machine must be predicted at least this much faster...
pub(super) const MIN_GAIN_FRACTION: f64 = 0.15;
/// ...and save at least this many milliseconds.
pub(super) const MIN_GAIN_MS: f64 = 2_000.0;
/// Setup never predicted below this: an offer always seals the scene and crosses the network.
const MIN_SETUP_MS: f64 = 1_000.0;
/// Work more than this many times the largest locally measured is not extrapolated: auto renders
/// it here first, so a fixed cost hidden in a small local render cannot inflate the local estimate.
const MAX_EXTRAPOLATION: f64 = 32.0;
/// Bounds of one split's measured/predicted ratio: one outlier moves the estimate only so far.
const SPLIT_RATIO_MIN: f64 = 0.5;
const SPLIT_RATIO_MAX: f64 = 4.0;
/// Observations after which an optimistic split ratio is trusted fully (a prior of 1 weighs one).
const SPLIT_TRUST: u32 = 8;
/// Most auto decisions a fallback keeps local in a row.
const MAX_BACKOFF: u32 = 16;
/// Weight kept by older observations on each new one.
const DECAY: f64 = 0.7;

/// Where auto renders a still.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Choice {
    Local,
    Remote,
    Split,
}

impl Choice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
            Self::Split => "split",
        }
    }
}

/// Home renders `floor(total / 3)` samples (at least one) and the worker the rest; `None` when
/// there are too few samples to divide.
pub(super) fn split_samples(total: u32) -> Option<(u32, u32)> {
    (total >= 2).then(|| {
        let home = (total / 3).max(1);
        (home, total - home)
    })
}

/// One comparable still: the history key and its workload.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Probe {
    key: u64,
    pub can_split: bool,
    /// Output pixels after the percentage.
    pixels: u64,
    samples: u32,
}

impl Probe {
    /// `scene` names everything that makes timings comparable besides the workload: session,
    /// file, scene and camera; `backend` is this machine's Cycles backend.
    pub fn new(scene: &[&str], backend: &str, pixels: u64, samples: u32) -> Self {
        let mut hasher = DefaultHasher::new();
        scene.hash(&mut hasher);
        backend.hash(&mut hasher);
        Self {
            key: hasher.finish(),
            can_split: true,
            pixels,
            samples,
        }
    }

    /// Megasample-pixels, so the fits stay well-conditioned.
    fn work(&self) -> f64 {
        self.pixels as f64 * f64::from(self.samples) / 1e6
    }

    fn split(&self) -> Option<(f64, f64)> {
        if !self.can_split {
            return None;
        }
        let (home, worker) = split_samples(self.samples)?;
        let total = f64::from(self.samples);
        Some((
            self.work() * f64::from(home) / total,
            self.work() * f64::from(worker) / total,
        ))
    }
}

/// What a finished still measured.
#[derive(Debug, Clone, Copy)]
pub(super) enum Observation<'a> {
    /// The ordinary local path rendered it: wall time of render and write.
    Local { wall_ms: f64 },
    /// A worker rendered it whole: the run's wall time and the worker's render time.
    Remote {
        wall_ms: f64,
        render_ms: f64,
        backend: &'a str,
    },
    /// Home and a worker rendered it together.
    Split { wall_ms: f64, backend: &'a str },
    /// A remote or split run was dispatched or offered but home rendered it, or the farm
    /// declined it.
    Fallback,
}

/// The decision and everything it was based on, for the result's `farm` object.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Decision {
    pub choice: Choice,
    pub reason: &'static str,
    /// Predicted wall ms for local, remote and split, when history was consulted.
    estimates: Option<[Option<f64>; 3]>,
    /// Measured observations behind the local, remote and split estimates.
    history: Option<[u32; 3]>,
}

impl Decision {
    /// Auto stays local before consulting history (farm off, an ineligible still, no worker).
    pub fn local(reason: &'static str) -> Self {
        Self {
            choice: Choice::Local,
            reason,
            estimates: None,
            history: None,
        }
    }

    pub fn json(&self) -> Value {
        let mut out = json!({"placement": self.choice.as_str(), "reason": self.reason});
        if let Some([local, remote, split]) = self.estimates {
            let ms = |v: Option<f64>| v.map(|v| v.round() as u64);
            out["estimate_ms"] =
                json!({"local": ms(local), "remote": ms(remote), "split": ms(split)});
        }
        if let Some([local, remote, split]) = self.history {
            out["history"] = json!({"local": local, "remote": remote, "split": split});
        }
        out
    }
}

/// Exponentially decayed least squares of `y = a + b x` with `a, b >= 0`. With one distinct
/// `x`, it scales through the origin.
#[derive(Debug, Clone, Copy, Default)]
struct Fit {
    n: u32,
    w: f64,
    x: f64,
    y: f64,
    xx: f64,
    xy: f64,
    /// Largest `x` observed.
    hi: f64,
}

impl Fit {
    fn add(&mut self, x: f64, y: f64) {
        if !(x.is_finite() && y.is_finite() && x > 0.0 && y >= 0.0) {
            return;
        }
        for v in [
            &mut self.w,
            &mut self.x,
            &mut self.y,
            &mut self.xx,
            &mut self.xy,
        ] {
            *v *= DECAY;
        }
        self.w += 1.0;
        self.x += x;
        self.y += y;
        self.xx += x * x;
        self.xy += x * y;
        self.hi = self.hi.max(x);
        self.n = self.n.saturating_add(1);
    }

    fn predict(&self, x: f64) -> Option<f64> {
        if self.n == 0 || self.w <= 0.0 {
            return None;
        }
        let (mx, my) = (self.x / self.w, self.y / self.w);
        if mx <= 0.0 {
            return None;
        }
        let var = self.xx / self.w - mx * mx;
        if var <= (0.05 * mx).powi(2) {
            return Some(my / mx * x);
        }
        let slope = ((self.xy / self.w - mx * my) / var).max(0.0);
        let intercept = (my - slope * mx).clamp(0.0, my);
        let slope = (my - intercept) / mx;
        Some(intercept + slope * x)
    }
}

/// A remote run's fixed setup. Seal, staging, offer and transfer of a still barely depend on its
/// resolution, so a smoke test at a small size never scales a later large one. The estimate is
/// the larger of the decayed mean and the latest value: a faster run lowers it only gradually,
/// a slower one raises it at once.
#[derive(Debug, Clone, Copy, Default)]
struct Setup {
    n: u32,
    w: f64,
    sum: f64,
    last: f64,
}

impl Setup {
    fn add(&mut self, ms: f64) {
        if !(ms.is_finite() && ms >= 0.0) {
            return;
        }
        self.w = self.w * DECAY + 1.0;
        self.sum = self.sum * DECAY + ms;
        self.last = ms;
        self.n = self.n.saturating_add(1);
    }

    fn predict(&self) -> Option<f64> {
        (self.n > 0).then(|| (self.sum / self.w).max(self.last).max(MIN_SETUP_MS))
    }
}

/// Measured over predicted wall time of split runs, each bounded to
/// [`SPLIT_RATIO_MIN`]..[`SPLIT_RATIO_MAX`]. A ratio below 1 is trusted in proportion to how
/// often it was seen (against a prior of 1 weighing one observation); a ratio above 1 at once.
#[derive(Debug, Clone, Copy, Default)]
struct Ratio {
    n: u32,
    w: f64,
    sum: f64,
}

impl Ratio {
    fn add(&mut self, ratio: f64) {
        if !ratio.is_finite() || ratio <= 0.0 {
            return;
        }
        self.w = self.w * DECAY + 1.0;
        self.sum = self.sum * DECAY + ratio.clamp(SPLIT_RATIO_MIN, SPLIT_RATIO_MAX);
        self.n = self.n.saturating_add(1);
    }

    fn factor(&self) -> f64 {
        if self.n == 0 {
            return 1.0;
        }
        let ratio = self.sum / self.w;
        if ratio >= 1.0 {
            return ratio;
        }
        let seen = f64::from(self.n.min(SPLIT_TRUST));
        (seen * ratio + 1.0) / (seen + 1.0)
    }
}

/// A split's two lanes before correction: home's share, and the worker's setup and render.
struct SplitParts {
    home: f64,
    setup: f64,
    worker: f64,
}

impl SplitParts {
    fn uncorrected(&self) -> f64 {
        self.home.max(self.setup + self.worker)
    }
}

#[derive(Debug, Clone, Default)]
struct Entry {
    key: u64,
    used: u64,
    local: Fit,
    /// The worker's render time; reset when a different backend renders.
    worker: Fit,
    worker_backend: Option<String>,
    setup: Setup,
    split: Ratio,
    misses: u32,
    backoff: u32,
    since_local: u32,
}

impl Entry {
    fn setup_ms(&self) -> f64 {
        self.setup.predict().unwrap_or(COLD_OVERHEAD_MS)
    }

    /// The worker's render of `work`; cold, assumed no faster than this machine.
    fn worker_ms(&self, work: f64) -> f64 {
        self.worker
            .predict(work)
            .or_else(|| self.local.predict(work))
            .unwrap_or(0.0)
    }

    fn remote_ms(&self, work: f64) -> f64 {
        self.setup_ms() + self.worker_ms(work)
    }

    fn split_parts(&self, probe: &Probe) -> Option<SplitParts> {
        let (home, worker) = probe.split()?;
        Some(SplitParts {
            home: self.local.predict(home)?,
            setup: self.setup_ms(),
            worker: self.worker_ms(worker),
        })
    }

    /// The corrected split: a slow history scales the whole run up; a fast one scales only the
    /// worker's render down, never home's share or the worker's setup.
    fn split_ms(&self, probe: &Probe) -> Option<f64> {
        let parts = self.split_parts(probe)?;
        let factor = self.split.factor();
        Some(
            (factor * parts.uncorrected())
                .max(parts.home)
                .max(parts.setup + factor * parts.worker),
        )
    }

    fn reset_worker(&mut self, backend: &str) {
        if self.worker_backend.as_deref() != Some(backend) {
            self.worker = Fit::default();
            self.split = Ratio::default();
            self.worker_backend = Some(backend.to_owned());
        }
    }

    fn succeeded(&mut self) {
        self.misses = 0;
        self.backoff = 0;
        self.since_local = self.since_local.saturating_add(1);
    }
}

/// Timing history of this process's comparable stills.
#[derive(Debug, Default)]
pub(super) struct History {
    entries: Vec<Entry>,
    clock: u64,
}

impl History {
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            clock: 0,
        }
    }

    fn entry(&mut self, key: u64) -> &mut Entry {
        self.clock += 1;
        let used = self.clock;
        let at = match self.entries.iter().position(|e| e.key == key) {
            Some(at) => at,
            None => {
                if self.entries.len() >= MAX_KEYS
                    && let Some(oldest) =
                        (0..self.entries.len()).min_by_key(|i| self.entries[*i].used)
                {
                    self.entries.swap_remove(oldest);
                }
                self.entries.push(Entry {
                    key,
                    ..Entry::default()
                });
                self.entries.len() - 1
            }
        };
        let entry = &mut self.entries[at];
        entry.used = used;
        entry
    }

    /// Choose a placement for `probe`; the caller has already checked eligibility and that a
    /// worker is available.
    pub fn decide(&mut self, probe: &Probe) -> Decision {
        let entry = self.entry(probe.key);
        let history = [entry.local.n, entry.worker.n, entry.split.n];
        let cold = Decision {
            history: Some(history),
            ..Decision::local("cold_local_first")
        };
        if entry.backoff > 0 {
            entry.backoff -= 1;
            return Decision {
                reason: "recent_fallback",
                ..cold
            };
        }
        // Edits need not change the camera or file name. Refresh the local
        // baseline occasionally without duplicating any render.
        if entry.since_local >= 16 {
            return Decision {
                reason: "refresh_local",
                ..cold
            };
        }
        let work = probe.work();
        if work > entry.local.hi * MAX_EXTRAPOLATION {
            return cold;
        }
        let Some(local) = entry.local.predict(work) else {
            return cold;
        };
        let remote = entry.remote_ms(work);
        let split = entry.split_ms(probe);
        let (choice, best) = match split {
            Some(split) if split < remote => (Choice::Split, split),
            _ => (Choice::Remote, remote),
        };
        let wins = best <= local * (1.0 - MIN_GAIN_FRACTION) && local - best >= MIN_GAIN_MS;
        Decision {
            choice: if wins { choice } else { Choice::Local },
            reason: if wins {
                "predicted_faster"
            } else {
                "predicted_local"
            },
            estimates: Some([Some(local), Some(remote), split]),
            history: Some(history),
        }
    }

    pub fn record(&mut self, probe: &Probe, observation: Observation<'_>) {
        let entry = self.entry(probe.key);
        match observation {
            Observation::Local { wall_ms } => {
                entry.since_local = 0;
                entry.local.add(probe.work(), wall_ms);
            }
            Observation::Remote {
                wall_ms,
                render_ms,
                backend,
            } => {
                entry.reset_worker(backend);
                let render = render_ms.clamp(0.0, wall_ms);
                if render > 0.0 {
                    entry.worker.add(probe.work(), render);
                }
                entry.setup.add(wall_ms - render);
                entry.succeeded();
            }
            Observation::Split { wall_ms, backend } => {
                entry.reset_worker(backend);
                if let Some(parts) = entry.split_parts(probe) {
                    entry.split.add(wall_ms / parts.uncorrected());
                }
                entry.succeeded();
            }
            Observation::Fallback => {
                entry.misses = entry.misses.saturating_add(1);
                entry.backoff = 1u32
                    .checked_shl(entry.misses)
                    .unwrap_or(MAX_BACKOFF)
                    .min(MAX_BACKOFF);
            }
        }
    }
}

/// The process-wide history: sessions share a daemon process, keys keep them apart.
static HISTORY: Mutex<History> = Mutex::new(History::new());

fn history() -> std::sync::MutexGuard<'static, History> {
    HISTORY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn decide(probe: &Probe) -> Decision {
    history().decide(probe)
}

pub(super) fn record(probe: &Probe, observation: Observation<'_>) {
    history().record(probe, observation)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HD: u64 = 1280 * 720;
    const SCENE: [&str; 4] = ["film", "/a.blend", "Scene", "Camera"];

    fn sized(pixels: u64, samples: u32) -> Probe {
        Probe::new(&SCENE, "METAL", pixels, samples)
    }

    fn probe(samples: u32) -> Probe {
        sized(HD, samples)
    }

    /// Local Metal and remote OptiX at 1280x720, as CROSS-OS-VALIDATION.md measured them:
    /// local 2.1 s + 0.17 s/sample, remote 18.4 s of setup and 2.4 s of render at 128 samples.
    fn measured() -> History {
        let mut h = History::new();
        h.record(&probe(32), Observation::Local { wall_ms: 7_290.0 });
        h.record(&probe(128), Observation::Local { wall_ms: 22_730.0 });
        h.record(
            &probe(128),
            Observation::Remote {
                wall_ms: 20_770.0,
                render_ms: 2_400.0,
                backend: "OPTIX",
            },
        );
        h
    }

    fn estimate(d: &Decision, placement: &str) -> f64 {
        d.json()["estimate_ms"][placement].as_f64().unwrap()
    }

    #[test]
    fn auto_refreshes_the_local_baseline_without_duplicate_work() {
        let mut h = measured();
        let p = probe(512);
        for _ in 0..16 {
            h.record(
                &p,
                Observation::Remote {
                    wall_ms: 15000.0,
                    render_ms: 12000.0,
                    backend: "OPTIX",
                },
            );
        }
        assert_eq!(h.decide(&p).reason, "refresh_local");
        h.record(&p, Observation::Local { wall_ms: 72000.0 });
        assert_ne!(h.decide(&p).reason, "refresh_local");
    }

    #[test]
    fn split_gives_home_a_third_of_the_samples_and_at_least_one() {
        assert_eq!(split_samples(1), None);
        assert_eq!(split_samples(2), Some((1, 1)));
        assert_eq!(split_samples(3), Some((1, 2)));
        assert_eq!(split_samples(128), Some((42, 86)));
    }

    #[test]
    fn auto_measures_locally_before_anything_else() {
        let mut h = History::new();
        let d = h.decide(&probe(4096));
        assert_eq!((d.choice, d.reason), (Choice::Local, "cold_local_first"));
        assert_eq!(d.json()["history"]["local"], 0);
    }

    #[test]
    fn work_far_beyond_the_largest_local_render_is_measured_here_first() {
        let mut h = History::new();
        // A 25% one-sample check: its fixed cost would make a full render look very slow here.
        h.record(&sized(HD / 16, 1), Observation::Local { wall_ms: 1_500.0 });
        let d = h.decide(&probe(4096));
        assert_eq!((d.choice, d.reason), (Choice::Local, "cold_local_first"));
        assert!(d.json().get("estimate_ms").is_none());
        // Within range, history is consulted.
        assert_eq!(h.decide(&sized(HD / 16, 8)).reason, "predicted_local");
    }

    #[test]
    fn cold_remote_never_wins_and_cold_split_only_for_long_renders() {
        let mut h = History::new();
        h.record(&probe(32), Observation::Local { wall_ms: 7_290.0 });
        h.record(&probe(128), Observation::Local { wall_ms: 22_730.0 });
        // 128 samples: 20 s setup outweighs two thirds of 22.7 s.
        let d = h.decide(&probe(128));
        assert_eq!((d.choice, d.reason), (Choice::Local, "predicted_local"));
        // 2048 samples (~5.5 min here): a same-speed worker taking two thirds wins.
        let d = h.decide(&probe(2048));
        assert_eq!(d.choice, Choice::Split, "{d:?}");
        assert!(estimate(&d, "remote") > estimate(&d, "local"), "{d:?}");
    }

    #[test]
    fn measured_remote_wins_only_where_its_setup_is_paid_back() {
        let mut h = measured();
        // The 32 and 128 sample cases the reference pair measured stay local.
        for samples in [32, 128] {
            let d = h.decide(&probe(samples));
            assert_eq!(d.choice, Choice::Local, "{samples}: {d:?}");
        }
        // 512 samples: local ~84 s, remote ~18 s of setup + a fast worker.
        let d = h.decide(&probe(512));
        assert_eq!((d.choice, d.reason), (Choice::Remote, "predicted_faster"));
        assert_eq!(d.json()["history"]["remote"], 1);
    }

    #[test]
    fn a_quarter_size_still_keeps_the_full_setup_and_stays_local() {
        let mut h = measured();
        // 25%: 320x180 at 512 samples is the work of HD at 32 samples, ~7.3 s here. The setup
        // measured at HD is not scaled down with the pixels.
        let d = h.decide(&sized(320 * 180, 512));
        assert_eq!((d.choice, d.reason), (Choice::Local, "predicted_local"));
        assert!(estimate(&d, "remote") >= 18_370.0, "{d:?}");
        assert!(estimate(&d, "split") >= 18_370.0, "{d:?}");
    }

    #[test]
    fn an_early_small_remote_smoke_does_not_inflate_a_later_setup() {
        let uhd = 3840 * 2160;
        let hd = |h: &mut History| {
            h.record(
                &probe(128),
                Observation::Remote {
                    wall_ms: 20_770.0,
                    render_ms: 2_400.0,
                    backend: "OPTIX",
                },
            )
        };
        let mut h = History::new();
        h.record(&probe(32), Observation::Local { wall_ms: 7_290.0 });
        h.record(&probe(128), Observation::Local { wall_ms: 22_730.0 });
        // A 64x64 one-sample smoke with a quick setup, then the real HD still.
        h.record(
            &sized(64 * 64, 1),
            Observation::Remote {
                wall_ms: 5_000.0,
                render_ms: 50.0,
                backend: "OPTIX",
            },
        );
        hd(&mut h);
        assert_eq!(h.entry(probe(1).key).setup.predict(), Some(18_370.0));
        // At 4K, setup stays the measured 18.4 s instead of growing with pixels.
        let d = h.decide(&sized(uhd, 128));
        let worker = h.entry(probe(1).key).worker_ms(sized(uhd, 128).work());
        assert!(
            (estimate(&d, "remote") - (18_370.0 + worker)).abs() < 1.0,
            "{d:?}"
        );
        assert_eq!(d.choice, Choice::Remote, "{d:?}");

        // A slow first smoke (a cold worker) is bounded by what was measured, never scaled up.
        let mut h = History::new();
        h.record(
            &sized(64 * 64, 1),
            Observation::Remote {
                wall_ms: 30_000.0,
                render_ms: 50.0,
                backend: "OPTIX",
            },
        );
        hd(&mut h);
        let setup = h.entry(probe(1).key).setup.predict().unwrap();
        assert!((18_370.0..29_950.0).contains(&setup), "{setup}");
        for _ in 0..6 {
            hd(&mut h);
        }
        let setup = h.entry(probe(1).key).setup.predict().unwrap();
        assert!(setup < 18_370.0 * 1.05, "recovers from the smoke: {setup}");
    }

    #[test]
    fn a_fast_large_split_never_makes_a_small_split_win() {
        let mut h = measured();
        // 2048 samples split in 40 s, far under the ~112 s home share predicted.
        h.record(
            &probe(2048),
            Observation::Split {
                wall_ms: 40_000.0,
                backend: "OPTIX",
            },
        );
        let d = h.decide(&probe(32));
        assert_eq!((d.choice, d.reason), (Choice::Local, "predicted_local"));
        // Setup and the worker's render keep the split above the 7.3 s local render.
        assert!(estimate(&d, "split") >= 18_370.0, "{d:?}");
        // One fast run moves the correction only part of the way to its (bounded) ratio.
        let factor = h.entry(probe(1).key).split.factor();
        assert!((0.7..0.8).contains(&factor), "{factor}");
    }

    #[test]
    fn a_split_that_ran_slow_is_learned_and_stops_being_chosen() {
        let mut h = History::new();
        h.record(&probe(32), Observation::Local { wall_ms: 7_290.0 });
        h.record(&probe(128), Observation::Local { wall_ms: 22_730.0 });
        let p = probe(2048);
        assert_eq!(h.decide(&p).choice, Choice::Split);
        let local = estimate(&h.decide(&p), "local");
        for _ in 0..3 {
            h.record(
                &p,
                Observation::Split {
                    wall_ms: local * 1.1,
                    backend: "OPTIX",
                },
            );
        }
        let d = h.decide(&p);
        assert_eq!(d.choice, Choice::Local, "{d:?}");
        assert!(estimate(&d, "split") > local, "{d:?}");
        assert_eq!(d.json()["history"]["split"], 3);
    }

    #[test]
    fn split_ratios_are_bounded_and_optimism_needs_repetition() {
        let mut r = Ratio::default();
        assert_eq!(r.factor(), 1.0);
        r.add(0.01);
        assert_eq!(r.factor(), (SPLIT_RATIO_MIN + 1.0) / 2.0);
        for _ in 0..20 {
            r.add(0.01);
        }
        let trusted = f64::from(SPLIT_TRUST);
        assert!((r.factor() - (trusted * 0.5 + 1.0) / (trusted + 1.0)).abs() < 1e-9);
        let mut r = Ratio::default();
        r.add(100.0);
        assert_eq!(r.factor(), SPLIT_RATIO_MAX, "slow is believed at once");
        r.add(f64::NAN);
        r.add(-1.0);
        assert_eq!(r.n, 1);
    }

    #[test]
    fn fallbacks_back_off_exponentially_and_success_resets() {
        let mut h = measured();
        let p = probe(512);
        h.record(&p, Observation::Fallback);
        for _ in 0..2 {
            assert_eq!(h.decide(&p).reason, "recent_fallback");
        }
        assert_eq!(h.decide(&p).choice, Choice::Remote);
        h.record(&p, Observation::Fallback);
        let local = (0..10)
            .take_while(|_| h.decide(&p).reason == "recent_fallback")
            .count();
        assert_eq!(local, 4);
        for _ in 0..10 {
            h.record(&p, Observation::Fallback);
        }
        let local = (0..40)
            .take_while(|_| h.decide(&p).reason == "recent_fallback")
            .count();
        assert_eq!(local, MAX_BACKOFF as usize);
        // A successful remote or split run ends an ongoing back-off at once.
        for success in [
            Observation::Remote {
                wall_ms: 20_000.0,
                render_ms: 2_000.0,
                backend: "OPTIX",
            },
            Observation::Split {
                wall_ms: 30_000.0,
                backend: "OPTIX",
            },
        ] {
            for _ in 0..5 {
                h.record(&p, Observation::Fallback);
            }
            assert_eq!(h.decide(&p).reason, "recent_fallback");
            h.record(&p, success);
            assert_ne!(h.decide(&p).reason, "recent_fallback", "{success:?}");
            h.record(&p, Observation::Fallback);
            assert_eq!(h.entry(p.key).backoff, 2, "misses restart: {success:?}");
            h.record(&p, success);
        }
    }

    #[test]
    fn keys_separate_scene_and_backend_and_the_table_is_bounded() {
        let mut h = measured();
        let other = Probe::new(&SCENE, "CPU", HD, 512);
        assert_eq!(h.decide(&other).reason, "cold_local_first");
        let other = Probe::new(&["film", "/b.blend", "Scene", "Camera"], "METAL", HD, 512);
        assert_eq!(h.decide(&other).reason, "cold_local_first");
        for i in 0..(MAX_KEYS * 2) {
            let name = format!("scene{i}");
            h.record(
                &Probe::new(&["s", name.as_str()], "METAL", HD, 8),
                Observation::Local { wall_ms: 1.0 },
            );
        }
        assert_eq!(h.entries.len(), MAX_KEYS);
        // The oldest keys went first, including the measured one.
        assert_eq!(h.decide(&probe(512)).reason, "cold_local_first");
    }

    #[test]
    fn a_different_worker_backend_starts_its_render_fit_again() {
        let mut h = measured();
        h.record(
            &probe(512),
            Observation::Split {
                wall_ms: 30_000.0,
                backend: "OPTIX",
            },
        );
        h.record(
            &probe(128),
            Observation::Remote {
                wall_ms: 40_000.0,
                render_ms: 30_000.0,
                backend: "CUDA",
            },
        );
        let e = h.entry(probe(1).key);
        assert_eq!((e.worker.n, e.split.n), (1, 0));
        assert_eq!(e.setup.n, 2, "setup is the home's and the link's, kept");
    }

    #[test]
    fn setup_is_flat_pessimistic_and_floored() {
        let mut s = Setup::default();
        assert_eq!(s.predict(), None);
        s.add(100.0);
        assert_eq!(s.predict(), Some(MIN_SETUP_MS));
        let mut s = Setup::default();
        s.add(10_000.0);
        s.add(20_000.0);
        assert_eq!(s.predict(), Some(20_000.0), "a slower run counts at once");
        s.add(5_000.0);
        let v = s.predict().unwrap();
        assert!(v > 10_000.0, "a faster run lowers it gradually: {v}");
        s.add(f64::NAN);
        s.add(-1.0);
        assert_eq!(s.n, 3);
    }

    #[test]
    fn fit_learns_a_fixed_cost_and_a_rate_and_ignores_bad_samples() {
        let mut f = Fit::default();
        assert_eq!(f.predict(1.0), None);
        f.add(1.0, 12.0);
        assert_eq!(f.predict(2.0), Some(24.0));
        f.add(3.0, 16.0);
        let y = f.predict(5.0).unwrap();
        assert!((y - 20.0).abs() < 1e-6, "{y}");
        f.add(0.0, 1.0);
        f.add(1.0, f64::NAN);
        f.add(1.0, -1.0);
        assert_eq!((f.n, f.hi), (2, 3.0));
        // A falling line is clamped: never a negative rate.
        let mut f = Fit::default();
        f.add(1.0, 10.0);
        f.add(2.0, 5.0);
        assert!(f.predict(100.0).unwrap() >= 0.0);
    }

    #[test]
    fn decisions_report_only_what_was_consulted() {
        let d = Decision::local("farm_disabled");
        assert_eq!(
            d.json(),
            json!({"placement": "local", "reason": "farm_disabled"})
        );
        let mut h = measured();
        let one = probe(1);
        let v = h.decide(&one).json();
        assert!(v["estimate_ms"]["split"].is_null(), "{v}");
        assert!(v["estimate_ms"]["local"].is_u64(), "{v}");
    }
}
