//! Deterministic single-run pull scheduler.
//!
//! One `Scheduler` owns the frames of one sealed run. Lanes (the home render
//! lane and admitted workers) pull slices; the scheduler never pushes, never
//! talks to the network and never reads the clock. Every decision is a pure
//! function of its state plus the caller's `Instant`, so the broker can drive it
//! under its lock from a heartbeat loop and tests can run without sleeping.
//!
//! Guarantees:
//!
//! * a unit is verified at most once and a verified ordinal is never issued
//!   again;
//! * a slice is contiguous ordinals of one recipe and never spans a gap left by
//!   a retry;
//! * a slice is fenced by `(owner, attempt)`, stops being current after 15 s
//!   unless renewed, and can be handed out at most `MAX_ATTEMPTS` times;
//! * the first slice of a cold lane is one unit, so a newcomer measures itself
//!   before it is trusted with a large slice, and the tail shrinks to one unit
//!   per ready lane so fast lanes cannot absorb the finish;
//! * slice size follows a per-lane EWMA of steady frame time, targeting about
//!   20 s of work per lease.

use crate::leases::{LEASE_TTL, Lease, Owner};
use crate::{Hash, Id, Unit};
use anyhow::{Result, bail};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::time::Instant;

/// A unit is handed out at most this many times, home fallback included.
pub const MAX_ATTEMPTS: u8 = 3;

/// A slice targets this much render time.
const TARGET_SLICE_S: f64 = 20.0;
/// Absolute slice ceiling, independent of the run's `chunk_size`.
const MAX_SLICE: u32 = 64;
/// Frame time assumed before any lane has reported one.
const DEFAULT_FRAME_S: f64 = 1.0;
/// Weight of the newest steady observation in every EWMA.
const ALPHA: f64 = 0.25;
/// Frame times below this bound the growth of a slice.
const MIN_FRAME_S: f64 = 0.05;

/// Why a commit was refused.
///
/// `commit` returns this inside `anyhow::Error`; downcast with
/// `err.downcast_ref::<Reject>()` to map it onto a wire error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    /// Not leased to this owner and attempt any more, or the lease ran out.
    Stale,
    /// The unit is already verified with a different hash.
    Conflict,
    /// The run was cancelled; nothing may commit.
    Cancelled,
}

impl fmt::Display for Reject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Stale => "lease is stale",
            Self::Conflict => "unit already verified with another hash",
            Self::Cancelled => "run was cancelled",
        })
    }
}

impl std::error::Error for Reject {}

#[derive(Clone, Copy, Debug)]
enum State {
    Pending,
    Leased { owner: Owner, attempt: Id },
    Done { sha256: Hash },
    Dropped,
}

#[derive(Debug)]
struct Slot {
    unit: Unit,
    /// How many times this unit has been leased, capped by `MAX_ATTEMPTS`.
    attempts: u8,
    state: State,
}

#[derive(Debug)]
struct Live {
    owner: Owner,
    deadline: Instant,
    /// Ordinals of this lease that are still unverified, ascending.
    units: Vec<u32>,
}

/// EWMA frame time. The first observation of a lane carries compile and warm-up
/// time and is kept apart, so it cannot inflate the steady estimate.
#[derive(Clone, Copy, Debug, Default)]
struct LaneStats {
    cold_ms: Option<f64>,
    warm_ms: f64,
    warm: u32,
}

impl LaneStats {
    fn observe(&mut self, ms: f64) {
        if self.cold_ms.is_none() {
            self.cold_ms = Some(ms);
            return;
        }
        self.warm = self.warm.saturating_add(1);
        self.warm_ms = if self.warm == 1 {
            ms
        } else {
            ALPHA * ms + (1.0 - ALPHA) * self.warm_ms
        };
    }

    fn seconds(&self) -> Option<f64> {
        let ms = if self.warm > 0 {
            self.warm_ms
        } else {
            self.cold_ms?
        };
        Some(ms / 1000.0)
    }
}

/// The frames of one run, handed out one slice at a time.
#[derive(Debug)]
pub struct Scheduler {
    slots: Vec<Slot>,
    /// Ordinals with `State::Pending`, in issue order. A retry re-enters at the
    /// back so the head of the run keeps moving.
    queue: VecDeque<u32>,
    /// Live leases by attempt token.
    live: BTreeMap<Id, Live>,
    /// Per-peer steady estimates.
    lanes: BTreeMap<Hash, LaneStats>,
    /// Pooled steady estimate across lanes, used for `eta_s`.
    global: LaneStats,
    chunk_size: u32,
    cancelled: bool,
    /// Owners whose lease ran out since the last `expire`; reported once.
    losses: Vec<Owner>,
    /// Keep each unit's final attempt for the home actor. A remote-only run has no home
    /// lane to spend it on, so its single worker may use every attempt.
    home_reserve: bool,
}

impl Scheduler {
    /// A run of `frames` with one recipe (index 0) and the requested upper bound
    /// on a physical slice.
    pub fn new(frames: &[i32], chunk_size: u32) -> Result<Self> {
        Self::with_recipe(frames, chunk_size, 0)
    }

    /// Like `new`, for a unit table whose recipe index is not zero.
    pub fn with_recipe(frames: &[i32], chunk_size: u32, recipe_index: u32) -> Result<Self> {
        if frames.is_empty() {
            bail!("a run needs at least one frame");
        }
        if chunk_size == 0 {
            bail!("chunk size must be positive");
        }
        if u32::try_from(frames.len()).is_err() {
            bail!("run has too many frames");
        }
        let slots = frames
            .iter()
            .enumerate()
            .map(|(index, &frame)| Slot {
                unit: Unit {
                    ordinal: index as u32,
                    frame,
                    recipe_index,
                },
                attempts: 0,
                state: State::Pending,
            })
            .collect();
        let queue = (0..frames.len() as u32).collect();
        Ok(Self {
            slots,
            queue,
            live: BTreeMap::new(),
            lanes: BTreeMap::new(),
            global: LaneStats::default(),
            chunk_size,
            cancelled: false,
            losses: Vec::new(),
            home_reserve: true,
        })
    }

    /// A run that home never renders: remote lanes may take every attempt of a unit, so a
    /// lost lease can be retried on the worker instead of stranding the unit's last attempt.
    pub fn without_home_reserve(mut self) -> Self {
        self.home_reserve = false;
        self
    }

    /// Lease the next physical slice to `owner`, or `None` when there is nothing
    /// issuable.
    ///
    /// `ready_lanes` is how many lanes are ready to pull right now, this call
    /// included; it only decides when the tail is split one unit per lane.
    ///
    /// Expired leases are reclaimed here as well, so work cannot stall if the
    /// caller only pulls; `expire` is still how the broker learns which owners
    /// lost a lease.
    pub fn pull(&mut self, owner: Owner, ready_lanes: usize, now: Instant) -> Option<Lease> {
        self.issue(owner, ready_lanes, now, false)
    }

    /// A live home actor can always take the last attempt. Do not spend it
    /// on a lane that may yield, disconnect or return damaged bytes again,
    /// unless the run has no home lane at all.
    fn delegable(&self, ordinal: u32) -> bool {
        self.slots[ordinal as usize].attempts < MAX_ATTEMPTS - u8::from(self.home_reserve)
    }

    /// Some unit has been leased at least once.
    pub(crate) fn attempted(&self) -> bool {
        self.slots.iter().any(|slot| slot.attempts > 0)
    }

    pub(crate) fn can_delegate(&self) -> bool {
        self.queue.front().is_some_and(|&n| self.delegable(n))
    }

    pub(crate) fn pull_remote(
        &mut self,
        owner: Owner,
        ready_lanes: usize,
        now: Instant,
    ) -> Option<Lease> {
        self.issue(owner, ready_lanes, now, true)
    }

    fn issue(
        &mut self,
        owner: Owner,
        ready_lanes: usize,
        now: Instant,
        remote: bool,
    ) -> Option<Lease> {
        self.expire_inner(now);
        if self.cancelled {
            return None;
        }
        let remaining = self.queue.len();
        if remaining == 0 {
            return None;
        }
        let head = *self.queue.front()?;
        let limit = self.slice(owner, remaining, ready_lanes.max(1));
        let mut wanted = 0;
        while wanted < limit {
            let Some(next) = head.checked_add(wanted) else {
                break;
            };
            if self.queue.get(wanted as usize) != Some(&next) || (remote && !self.delegable(next)) {
                break;
            }
            wanted += 1;
        }
        if wanted == 0 {
            return None;
        }
        let attempt = self.fresh_attempt();
        let deadline = now + LEASE_TTL;
        let mut units = Vec::with_capacity(wanted as usize);
        let mut ordinals = Vec::with_capacity(wanted as usize);
        for _ in 0..wanted {
            let Some(ordinal) = self.queue.pop_front() else {
                break;
            };
            let Some(slot) = self.slots.get_mut(ordinal as usize) else {
                continue;
            };
            debug_assert!(matches!(slot.state, State::Pending));
            slot.attempts = slot.attempts.saturating_add(1);
            slot.state = State::Leased { owner, attempt };
            units.push(slot.unit);
            ordinals.push(ordinal);
        }
        if units.is_empty() {
            return None;
        }
        self.live.insert(
            attempt,
            Live {
                owner,
                deadline,
                units: ordinals,
            },
        );
        Some(Lease {
            owner,
            attempt,
            units,
            expires: deadline,
        })
    }

    /// Whether this exact attempt may still report `ordinal` at `now`.
    ///
    /// Call it on every fetch and frame check; it is the cheap fence that a
    /// queued or retransmitted message must pass.
    pub fn current(&self, owner: Owner, attempt: Id, ordinal: u32, now: Instant) -> bool {
        if self.cancelled {
            return false;
        }
        let Some(live) = self.live.get(&attempt) else {
            return false;
        };
        live.owner == owner && live.deadline > now && live.units.binary_search(&ordinal).is_ok()
    }

    /// Extend a live lease to 15 s from `now`.
    ///
    /// A lease that already ran out is not renewed: its units may have been
    /// reissued, and the worker must stop instead.
    pub fn renew(&mut self, owner: Owner, attempt: Id, now: Instant) -> bool {
        if self.cancelled {
            return false;
        }
        let Some(live) = self.live.get_mut(&attempt) else {
            return false;
        };
        if live.owner != owner || live.deadline <= now {
            return false;
        }
        live.deadline = now + LEASE_TTL;
        true
    }

    /// Accept one verified result.
    ///
    /// Returns `Ok(true)` for a new commit, `Ok(false)` for an identical
    /// retransmission of an already accepted result (the ACK was lost), and an
    /// error for a stale attempt (`Reject::Stale`), a different hash for a
    /// verified unit (`Reject::Conflict`) or a cancelled run
    /// (`Reject::Cancelled`).
    pub fn commit(
        &mut self,
        owner: Owner,
        attempt: Id,
        ordinal: u32,
        sha256: Hash,
        elapsed_ms: u64,
        now: Instant,
    ) -> Result<bool> {
        if self.cancelled {
            return Err(Reject::Cancelled.into());
        }
        let Ok(index) = usize::try_from(ordinal) else {
            return Err(Reject::Stale.into());
        };
        let Some(slot) = self.slots.get(index) else {
            return Err(Reject::Stale.into());
        };
        match slot.state {
            State::Done { sha256: accepted } => {
                return if accepted == sha256 {
                    Ok(false)
                } else {
                    Err(Reject::Conflict.into())
                };
            }
            State::Leased {
                owner: held,
                attempt: held_attempt,
            } => {
                if held != owner || held_attempt != attempt {
                    return Err(Reject::Stale.into());
                }
            }
            State::Pending | State::Dropped => return Err(Reject::Stale.into()),
        }
        let first_attempt = slot.attempts == 1;
        let Some((held_by, deadline)) = self
            .live
            .get(&attempt)
            .map(|live| (live.owner, live.deadline))
        else {
            return Err(Reject::Stale.into());
        };
        if held_by != owner || deadline <= now {
            if deadline <= now {
                self.expire_inner(now);
            }
            return Err(Reject::Stale.into());
        }
        if let Some(slot) = self.slots.get_mut(index) {
            slot.state = State::Done { sha256 };
        }
        let empty = if let Some(live) = self.live.get_mut(&attempt) {
            live.units.retain(|held| *held != ordinal);
            live.units.is_empty()
        } else {
            false
        };
        if empty {
            self.live.remove(&attempt);
        }
        if first_attempt {
            self.observe(owner, elapsed_ms);
        }
        Ok(true)
    }

    /// Requeue every unverified unit of `owner`'s leases.
    ///
    /// Used for an explicit yield, a lost connection or a revoke. Verified units
    /// stay verified and are never handed out again.
    pub fn release(&mut self, owner: Owner) {
        let attempts: Vec<Id> = self
            .live
            .iter()
            .filter(|(_, live)| live.owner == owner)
            .map(|(attempt, _)| *attempt)
            .collect();
        for attempt in attempts {
            if let Some(live) = self.live.remove(&attempt) {
                for ordinal in live.units {
                    self.requeue(ordinal);
                }
            }
        }
        self.losses.retain(|lost| *lost != owner);
    }

    /// Reclaim every lease that ran out at or before `now`.
    ///
    /// Returns the affected owners once each, including leases reclaimed by an
    /// earlier `pull`, so the broker can drop pins, cancel children and report a
    /// retry reason.
    pub fn expire(&mut self, now: Instant) -> Vec<Owner> {
        self.expire_inner(now);
        let mut out: Vec<Owner> = Vec::new();
        for owner in self.losses.drain(..) {
            if !out.contains(&owner) {
                out.push(owner);
            }
        }
        out
    }

    /// Fence the run.
    ///
    /// Every lease stops being current, unverified units return to `pending`
    /// for reporting, and nothing new is issued or committed. Verified units stay
    /// verified, so `complete` still tells the truth.
    pub fn cancel(&mut self) {
        if self.cancelled {
            return;
        }
        self.cancelled = true;
        for live in std::mem::take(&mut self.live).into_values() {
            for ordinal in live.units {
                self.requeue(ordinal);
            }
        }
    }

    /// Every unit is verified.
    pub fn complete(&self) -> bool {
        self.slots
            .iter()
            .all(|slot| matches!(slot.state, State::Done { .. }))
    }

    /// At least one unit used up `MAX_ATTEMPTS` without a verified result.
    pub fn failed(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| matches!(slot.state, State::Dropped))
    }

    /// The run was cancelled.
    pub fn cancelled(&self) -> bool {
        self.cancelled
    }

    /// Units that are unclaimed right now.
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// Units with an accepted result.
    pub fn verified(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| matches!(slot.state, State::Done { .. }))
            .count()
    }

    /// Units currently leased to some lane.
    pub fn in_flight(&self) -> usize {
        self.live.values().map(|live| live.units.len()).sum()
    }

    /// Units re-issued after their first attempt.
    pub fn retries(&self) -> usize {
        self.slots
            .iter()
            .map(|slot| usize::from(slot.attempts.saturating_sub(1)))
            .sum()
    }

    /// Units in the run.
    pub fn total(&self) -> usize {
        self.slots.len()
    }

    /// Units presently leased to `owner`, ascending.
    pub fn held_by(&self, owner: Owner) -> Vec<u32> {
        let mut out: Vec<u32> = self
            .live
            .values()
            .filter(|live| live.owner == owner)
            .flat_map(|live| live.units.iter().copied())
            .collect();
        out.sort_unstable();
        out
    }

    /// Deadline of a live lease, for the broker's heartbeat bookkeeping.
    pub fn deadline(&self, attempt: Id) -> Option<Instant> {
        self.live.get(&attempt).map(|live| live.deadline)
    }

    /// Coarse remaining wall time from the current lane count.
    pub fn eta_s(&self) -> u64 {
        self.estimate_s(self.live.len())
    }

    /// Coarse remaining wall time spread over `lanes` lanes.
    pub fn estimate_s(&self, lanes: usize) -> u64 {
        let units = self.pending().saturating_add(self.in_flight());
        if units == 0 {
            return 0;
        }
        let seconds = units as f64 * self.frame_seconds(None) / lanes.max(1) as f64;
        if seconds.is_finite() {
            seconds.ceil() as u64
        } else {
            u64::MAX
        }
    }

    /// Per-frame estimate for a lane, falling back to the pooled estimate and
    /// then to one second.
    pub fn frame_seconds(&self, owner: Option<Owner>) -> f64 {
        owner
            .and_then(|owner| self.lanes.get(&owner.peer))
            .and_then(LaneStats::seconds)
            .or_else(|| self.global.seconds())
            .unwrap_or(DEFAULT_FRAME_S)
    }

    /// Whether a lane has no steady measurement yet.
    pub fn is_cold(&self, owner: Owner) -> bool {
        self.lanes
            .get(&owner.peer)
            .is_none_or(|stats| stats.warm == 0)
    }

    /// Coarse cost of handing `units` to `owner`: transfer of `missing_bytes` at
    /// `link_bytes_per_s`, one frame of warm-up for a cold lane and the unit
    /// estimates. Queue wait, shader compilation beyond that warm-up and home
    /// finishing are the caller's to add.
    pub fn lane_estimate_s(
        &self,
        owner: Owner,
        units: usize,
        missing_bytes: u64,
        link_bytes_per_s: u64,
    ) -> f64 {
        let frame = self.frame_seconds(Some(owner));
        let warmup = if self.is_cold(owner) { frame } else { 0.0 };
        let transfer = if link_bytes_per_s == 0 {
            0.0
        } else {
            missing_bytes as f64 / link_bytes_per_s as f64
        };
        units as f64 * frame + warmup + transfer
    }

    fn expire_inner(&mut self, now: Instant) {
        let expired: Vec<Id> = self
            .live
            .iter()
            .filter(|(_, live)| live.deadline <= now)
            .map(|(attempt, _)| *attempt)
            .collect();
        for attempt in expired {
            if let Some(live) = self.live.remove(&attempt) {
                self.losses.push(live.owner);
                for ordinal in live.units {
                    self.requeue(ordinal);
                }
            }
        }
    }

    fn requeue(&mut self, ordinal: u32) {
        let Ok(index) = usize::try_from(ordinal) else {
            return;
        };
        let Some(slot) = self.slots.get_mut(index) else {
            return;
        };
        if !matches!(slot.state, State::Leased { .. }) {
            return;
        }
        slot.state = if slot.attempts >= MAX_ATTEMPTS {
            State::Dropped
        } else {
            State::Pending
        };
        if matches!(slot.state, State::Pending) {
            self.queue.push_back(ordinal);
        }
    }

    fn slice(&self, owner: Owner, remaining: usize, lanes: usize) -> u32 {
        // Home waits synchronously for each Pixels reply. A fast sequence
        // never hits the renewal timer, so give each reply its own deadline.
        if owner.is_home() {
            return 1;
        }
        let cap = self
            .chunk_size
            .min(MAX_SLICE)
            .min(u32::try_from(remaining).unwrap_or(u32::MAX));
        if cap <= 1 || self.is_cold(owner) || remaining <= lanes.saturating_mul(2) {
            return 1;
        }
        let seconds = self.frame_seconds(Some(owner)).max(MIN_FRAME_S);
        let ideal = (TARGET_SLICE_S / seconds).floor();
        if !ideal.is_finite() || ideal < 1.0 {
            return 1;
        }
        (ideal as u32).clamp(1, cap)
    }

    fn fresh_attempt(&self) -> Id {
        loop {
            let attempt: Id = crate::random();
            if !self.live.contains_key(&attempt) {
                return attempt;
            }
        }
    }

    fn observe(&mut self, owner: Owner, elapsed_ms: u64) {
        let ms = elapsed_ms.max(1) as f64;
        self.lanes.entry(owner.peer).or_default().observe(ms);
        self.global.observe(ms);
    }
}

/// Round-robin over the runs of one logical session.
///
/// Keep one per session so a long run cannot starve a short one that shares the
/// same lanes. `next` skips runs that cannot serve the lane right now.
#[derive(Clone, Copy, Debug, Default)]
pub struct Rotation {
    cursor: usize,
}

impl Rotation {
    pub const fn new() -> Self {
        Self { cursor: 0 }
    }

    /// The first eligible run index scanning from the cursor, advancing past
    /// the choice.
    pub fn next(&mut self, runs: usize, mut eligible: impl FnMut(usize) -> bool) -> Option<usize> {
        if runs == 0 {
            return None;
        }
        for step in 0..runs {
            let index = (self.cursor + step) % runs;
            if eligible(index) {
                self.cursor = (index + 1) % runs;
                return Some(index);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn owner(n: u8) -> Owner {
        Owner {
            peer: [n; 32],
            epoch: 1,
        }
    }

    fn sched(frames: usize, chunk: u32) -> Scheduler {
        let list: Vec<i32> = (0..frames as i32).collect();
        Scheduler::new(&list, chunk).expect("valid run")
    }

    fn sha(n: u32) -> Hash {
        let mut hash = [0u8; 32];
        hash[..4].copy_from_slice(&n.to_le_bytes());
        hash
    }

    fn commit_all(s: &mut Scheduler, o: Owner, l: &Lease, ms: u64, now: Instant) {
        for unit in &l.units {
            assert!(
                s.commit(o, l.attempt, unit.ordinal, sha(unit.ordinal), ms, now)
                    .expect("commit")
            );
        }
    }

    /// Two commits: the first is the cold sample, the second makes the lane warm.
    fn warm(s: &mut Scheduler, o: Owner, ms: u64, now: Instant) {
        for _ in 0..2 {
            let lease = s.pull(o, 1, now).expect("slice");
            assert_eq!(lease.units.len(), 1);
            commit_all(s, o, &lease, ms, now);
        }
    }

    #[test]
    fn construction_rejects_empty_runs_and_zero_chunks() {
        assert!(Scheduler::new(&[], 10).is_err());
        assert!(Scheduler::new(&[1], 0).is_err());
        assert!(Scheduler::new(&[-1, 0, 1], 1).is_ok());
    }

    #[test]
    fn home_takes_the_first_frame() {
        let t = Instant::now();
        let mut s = sched(8, 4);
        let lease = s.pull(Owner::HOME, 1, t).expect("first slice");
        assert_eq!(lease.owner, Owner::HOME);
        assert!(lease.owner.is_home());
        assert_eq!(lease.units.len(), 1, "a cold lane gets one unit");
        assert_eq!(lease.units[0].ordinal, 0);
        assert_eq!(lease.units[0].frame, 0);
        assert_eq!(lease.units[0].recipe_index, 0);
        assert_eq!(lease.expires, t + LEASE_TTL);
        assert_eq!(lease.ttl(), LEASE_TTL);
        assert!(lease.current(t));
        assert!(!lease.current(t + LEASE_TTL));
    }

    #[test]
    fn slices_are_contiguous_and_never_repeat() {
        let t = Instant::now();
        let mut s = sched(100, 8);
        let a = owner(1);
        warm(&mut s, a, 500, t);
        let mut seen = [false; 100];
        let mut verified = 0;
        let mut now = t;
        while let Some(lease) = s.pull(a, 1, now) {
            for pair in lease.units.windows(2) {
                assert_eq!(pair[1].ordinal, pair[0].ordinal + 1);
                assert_eq!(pair[1].frame, pair[0].frame + 1);
            }
            for unit in &lease.units {
                assert!(!seen[unit.ordinal as usize], "verified unit reissued");
                seen[unit.ordinal as usize] = true;
            }
            verified += lease.units.len();
            commit_all(&mut s, a, &lease, 500, now);
            now += Duration::from_millis(1);
        }
        assert_eq!(verified, 98, "two units were verified while warming up");
        assert!(s.complete());
        assert!(!s.failed());
        assert_eq!(s.verified(), 100);
        assert_eq!(s.pending(), 0);
        assert_eq!(s.in_flight(), 0);
        assert!(s.pull(a, 1, now).is_none());
    }

    #[test]
    fn commit_is_at_most_once() {
        let t = Instant::now();
        let mut s = sched(4, 2);
        let a = owner(1);
        let lease = s.pull(a, 1, t).expect("slice");
        let unit = lease.units[0];
        assert!(
            s.commit(a, lease.attempt, unit.ordinal, sha(1), 900, t)
                .expect("commit")
        );
        assert_eq!(s.verified(), 1);
        assert_eq!(s.in_flight(), 0);
        // The ACK was lost: the same result again is not a second commit.
        assert!(
            !s.commit(a, lease.attempt, unit.ordinal, sha(1), 900, t)
                .expect("retransmit")
        );
        assert_eq!(s.verified(), 1);
        let err = s
            .commit(a, lease.attempt, unit.ordinal, sha(2), 900, t)
            .expect_err("conflict");
        assert_eq!(err.downcast_ref::<Reject>(), Some(&Reject::Conflict));
    }

    #[test]
    fn stale_attempts_cannot_commit() {
        let t = Instant::now();
        let mut s = sched(6, 2);
        let a = owner(1);
        let b = owner(2);
        let lease = s.pull(a, 1, t).expect("slice");
        let ordinal = lease.units[0].ordinal;
        for err in [
            s.commit(b, lease.attempt, ordinal, sha(0), 10, t),
            s.commit(a, [9; 16], ordinal, sha(0), 10, t),
            s.commit(a, lease.attempt, 5, sha(0), 10, t),
            s.commit(a, lease.attempt, 99, sha(0), 10, t),
        ] {
            assert_eq!(
                err.expect_err("stale").downcast_ref::<Reject>(),
                Some(&Reject::Stale)
            );
        }
        assert!(s.current(a, lease.attempt, ordinal, t));
        assert!(!s.current(a, lease.attempt, 5, t));
        assert!(!s.current(a, lease.attempt, ordinal, t + LEASE_TTL));
        let late = s
            .commit(a, lease.attempt, ordinal, sha(0), 10, t + LEASE_TTL)
            .expect_err("late");
        assert_eq!(late.downcast_ref::<Reject>(), Some(&Reject::Stale));
        assert_eq!(s.in_flight(), 0);
        assert_eq!(s.pending(), 6);
    }

    #[test]
    fn expiry_requeues_and_counts_a_retry() {
        let t = Instant::now();
        let mut s = sched(1, 4);
        let a = owner(1);
        let b = owner(2);
        let first = s.pull(a, 1, t).expect("slice");
        let later = t + LEASE_TTL;
        assert_eq!(s.expire(later), vec![a]);
        assert_eq!(s.pending(), 1);
        assert!(!s.current(a, first.attempt, 0, later));
        let second = s.pull(b, 1, later).expect("retry slice");
        assert_ne!(second.attempt, first.attempt);
        assert_eq!(second.owner, b);
        assert_eq!(second.units[0].ordinal, 0);
        assert_eq!(s.retries(), 1);
        assert!(
            s.commit(b, second.attempt, 0, sha(0), 100, later)
                .expect("commit")
        );
        assert!(s.complete());
        assert!(s.pull(a, 1, later).is_none());
        assert!(s.expire(later + LEASE_TTL).is_empty());
    }

    #[test]
    fn remote_slice_stops_before_a_frames_final_attempt() {
        let now = Instant::now();
        let mut s = sched(6, 4);
        let fast = owner(1);
        warm(&mut s, fast, 500, now);
        // Hold ordinals 2..5 on four cold workers. Lose 3 once and
        // reissue it, then return the four ordinals in contiguous order.
        for n in 2..=5 {
            let l = s.pull_remote(owner(n), 1, now).unwrap();
            assert_eq!(l.units[0].ordinal, u32::from(n));
        }
        s.release(owner(3));
        assert_eq!(s.pull_remote(owner(3), 1, now).unwrap().units[0].ordinal, 3);
        for n in 2..=5 {
            s.release(owner(n));
        }
        let prefix = s.pull_remote(fast, 1, now).unwrap();
        assert_eq!(prefix.ordinals().collect::<Vec<_>>(), [2]);
        commit_all(&mut s, fast, &prefix, 500, now);
        assert!(s.pull_remote(fast, 1, now).is_none());
        let last = s.pull(Owner::HOME, 1, now).unwrap();
        assert_eq!(last.units[0].ordinal, 3);
        commit_all(&mut s, Owner::HOME, &last, 500, now);
        while let Some(l) = s.pull_remote(fast, 1, now) {
            commit_all(&mut s, fast, &l, 500, now);
        }
        assert!(s.complete());
    }

    #[test]
    fn a_remote_only_run_spends_every_attempt_on_its_worker() {
        let now = Instant::now();
        let worker = owner(1);
        // The shared default keeps the last attempt for home.
        let mut shared = sched(1, 4);
        for _ in 0..MAX_ATTEMPTS - 1 {
            assert!(shared.pull_remote(worker, 1, now).is_some());
            shared.release(worker);
        }
        assert!(!shared.can_delegate());
        assert!(shared.pull_remote(worker, 1, now).is_none());
        // Without a home lane the worker takes the third attempt, then the unit is dropped.
        let mut batch = sched(1, 4).without_home_reserve();
        for _ in 0..MAX_ATTEMPTS {
            assert!(batch.can_delegate());
            assert!(batch.pull_remote(worker, 1, now).is_some());
            batch.release(worker);
        }
        assert!(batch.failed() && !batch.can_delegate());
        assert!(batch.pull_remote(worker, 1, now).is_none());
    }

    #[test]
    fn one_warm_worker_covers_a_long_run_in_capped_contiguous_leases() {
        let mut now = Instant::now();
        let worker = owner(1);
        let mut s = sched(150, 64).without_home_reserve();
        let mut sizes = Vec::new();
        let mut next = 0;
        while let Some(lease) = s.pull_remote(worker, 1, now) {
            assert_eq!(lease.units[0].ordinal, next, "leases stay in run order");
            next += lease.units.len() as u32;
            sizes.push(lease.units.len());
            commit_all(&mut s, worker, &lease, 100, now);
            now += Duration::from_millis(1);
        }
        assert!(s.complete(), "{sizes:?}");
        // Two cold single units, then slices capped at 64 until the remainder.
        assert_eq!(sizes, [1, 1, 64, 64, 20]);
    }

    #[test]
    fn unit_is_dropped_after_the_attempt_cap() {
        let t = Instant::now();
        let mut s = sched(1, 4);
        let a = owner(1);
        let mut now = t;
        for round in 0..MAX_ATTEMPTS {
            let lease = s.pull(a, 1, now).expect("attempt");
            assert_eq!(lease.units.len(), 1);
            now += LEASE_TTL;
            assert_eq!(s.expire(now), vec![a]);
            if round + 1 < MAX_ATTEMPTS {
                assert_eq!(s.pending(), 1);
            }
        }
        assert_eq!(s.pending(), 0);
        assert!(s.failed());
        assert!(!s.complete());
        assert_eq!(s.retries(), usize::from(MAX_ATTEMPTS - 1));
        assert!(s.pull(a, 1, now).is_none());
    }

    #[test]
    fn renewable_lease_extends_its_deadline() {
        let t = Instant::now();
        let mut s = sched(2, 1);
        let a = owner(1);
        let renewed = s.pull(a, 1, t).expect("slice");
        let other = s.pull(a, 1, t).expect("second lane");
        assert!(s.renew(a, renewed.attempt, t + Duration::from_secs(10)));
        assert_eq!(
            s.deadline(renewed.attempt),
            Some(t + Duration::from_secs(25))
        );
        assert!(s.current(a, renewed.attempt, 0, t + Duration::from_secs(24)));
        assert!(!s.current(a, renewed.attempt, 0, t + Duration::from_secs(25)));
        assert!(
            s.commit(
                a,
                renewed.attempt,
                0,
                sha(0),
                10,
                t + Duration::from_secs(24)
            )
            .expect("commit inside renewal")
        );
        assert!(!s.renew(a, renewed.attempt, t + Duration::from_secs(25)));
        assert!(!s.renew(owner(2), other.attempt, t));
        assert!(!s.renew(a, [7; 16], t));
        assert!(!s.current(a, other.attempt, 1, t + Duration::from_secs(16)));
        assert_eq!(s.expire(t + Duration::from_secs(16)), vec![a]);
        assert_eq!(s.pending(), 1);
        assert!(s.commit(a, other.attempt, 1, sha(1), 10, t).is_err());
    }

    #[test]
    fn release_requeues_the_unfinished_tail() {
        let t = Instant::now();
        let mut s = sched(30, 8);
        let a = owner(1);
        let b = owner(2);
        warm(&mut s, a, 250, t);
        let lease = s.pull(a, 1, t).expect("slice");
        assert!(lease.units.len() > 2);
        let first = lease.units[0].ordinal;
        assert!(
            s.commit(a, lease.attempt, first, sha(first), 250, t)
                .expect("commit")
        );
        s.release(a);
        assert_eq!(s.verified(), 3);
        assert_eq!(s.in_flight(), 0);
        assert_eq!(s.pending(), 27);
        let mut got = Vec::new();
        while let Some(next) = s.pull(b, 1, t) {
            for unit in &next.units {
                got.push(unit.ordinal);
            }
            commit_all(&mut s, b, &next, 250, t);
        }
        assert_eq!(got.len(), 27);
        assert!(!got.contains(&first));
        assert!(s.complete());
    }

    #[test]
    fn cancel_fences_everything() {
        let t = Instant::now();
        let mut s = sched(10, 4);
        let a = owner(1);
        let lease = s.pull(a, 1, t).expect("slice");
        s.cancel();
        assert!(s.cancelled());
        assert!(s.pull(a, 1, t).is_none());
        assert!(!s.current(a, lease.attempt, 0, t));
        assert_eq!(s.in_flight(), 0);
        assert_eq!(s.pending(), 10);
        assert!(!s.complete());
        assert!(!s.renew(a, lease.attempt, t));
        let err = s
            .commit(a, lease.attempt, 0, sha(0), 5, t)
            .expect_err("fenced");
        assert_eq!(err.downcast_ref::<Reject>(), Some(&Reject::Cancelled));
    }

    #[test]
    fn cancel_keeps_verified_work() {
        let t = Instant::now();
        let mut s = sched(2, 1);
        let a = owner(1);
        let lease = s.pull(a, 1, t).expect("slice");
        assert!(s.commit(a, lease.attempt, 0, sha(0), 5, t).expect("commit"));
        s.cancel();
        assert_eq!(s.verified(), 1);
        assert_eq!(s.pending(), 1);
        assert!(!s.complete());
    }

    #[test]
    fn tail_shrinks_to_one_unit_per_ready_lane() {
        let t = Instant::now();
        let mut s = sched(40, 10);
        let a = owner(1);
        warm(&mut s, a, 1000, t);
        let lease = s.pull(a, 1, t).expect("full slice");
        assert_eq!(lease.units.len(), 10);
        s.release(a);
        let tail = s.pull(a, 20, t).expect("tail slice");
        assert_eq!(tail.units.len(), 1);
    }

    #[test]
    fn fast_home_frames_never_share_a_lease_deadline() {
        let mut now = Instant::now();
        let mut s = sched(200, 10);
        warm(&mut s, Owner::HOME, 2000, now);
        for _ in 0..10 {
            let lease = s.pull(Owner::HOME, 1, now).unwrap();
            assert_eq!(lease.units.len(), 1);
            now += Duration::from_secs(2);
            commit_all(&mut s, Owner::HOME, &lease, 2000, now);
        }
    }

    #[test]
    fn slice_sizing_follows_the_lane_estimate() {
        let t = Instant::now();
        let a = owner(1);
        for (ms, expected) in [(2000u64, 10usize), (7000, 2), (30_000, 1)] {
            let mut s = sched(200, 10);
            warm(&mut s, a, ms, t);
            let lease = s.pull(a, 1, t).expect("slice");
            assert_eq!(lease.units.len(), expected, "{ms} ms per frame");
        }
    }

    #[test]
    fn slice_is_capped_at_sixty_four() {
        let t = Instant::now();
        let mut s = sched(200, 200);
        let a = owner(1);
        warm(&mut s, a, 200, t);
        let lease = s.pull(a, 1, t).expect("slice");
        assert_eq!(lease.units.len(), 64);
    }

    #[test]
    fn counters_match_the_state_machine() {
        let t = Instant::now();
        let mut s = sched(12, 3);
        assert_eq!(s.total(), 12);
        assert_eq!(s.pending(), 12);
        assert!(s.eta_s() > 0);
        let a = owner(1);
        let lease = s.pull(a, 1, t).expect("slice");
        assert_eq!(s.held_by(a), vec![0]);
        assert_eq!(s.in_flight(), 1);
        assert_eq!(s.pending(), 11);
        commit_all(&mut s, a, &lease, 1000, t);
        assert_eq!(s.verified(), 1);
        assert_eq!(s.in_flight(), 0);
        assert_eq!(s.retries(), 0);
        assert_eq!(s.eta_s(), 11);
    }

    #[test]
    fn expire_reports_each_owner_once() {
        let t = Instant::now();
        let mut s = sched(4, 1);
        let a = owner(1);
        s.pull(a, 2, t).expect("lane one");
        s.pull(a, 2, t).expect("lane two");
        assert_eq!(s.in_flight(), 2);
        assert_eq!(s.expire(t + LEASE_TTL), vec![a]);
        assert_eq!(s.pending(), 4);
    }

    #[test]
    fn recipe_index_is_preserved() {
        let t = Instant::now();
        let mut s = Scheduler::with_recipe(&[3, 5], 1, 7).expect("valid run");
        let lease = s.pull(Owner::HOME, 1, t).expect("slice");
        assert_eq!(lease.units[0].recipe_index, 7);
        assert_eq!(lease.units[0].frame, 3);
    }

    #[test]
    fn rotation_shares_lanes_between_runs() {
        let mut rotation = Rotation::new();
        assert_eq!(rotation.next(3, |_| true), Some(0));
        assert_eq!(rotation.next(3, |_| true), Some(1));
        assert_eq!(rotation.next(3, |_| true), Some(2));
        assert_eq!(rotation.next(3, |_| true), Some(0));
        assert_eq!(rotation.next(3, |index| index != 1), Some(2));
        assert_eq!(rotation.next(3, |_| false), None);
        assert_eq!(Rotation::new().next(0, |_| true), None);
    }

    #[test]
    fn lane_estimate_includes_transfer_and_warmup() {
        let s = sched(10, 2);
        let a = owner(1);
        // One second per frame unknown, two units, one frame of warm-up and
        // one second for 1 MiB at 1 MiB/s.
        let estimate = s.lane_estimate_s(a, 2, 1 << 20, 1 << 20);
        assert!((estimate - 4.0).abs() < 1e-9, "{estimate}");
        assert!(s.frame_seconds(Some(a)) > 0.0);
        assert!(s.is_cold(a));
    }
}
