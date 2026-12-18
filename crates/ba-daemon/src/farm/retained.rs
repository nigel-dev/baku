//! One retained Windows GPU render child per sealed scene and recipe.
//!
//! The factory probe stays single use. The offer's first cold unit starts a
//! child under the unchanged boundary: per-job AppContainer, restricted
//! token, kill-on-close Job Object with its certified CPU, memory and process
//! limits, and a private runtime and scene copy. That child opens and
//! reload-verifies its sealed scene once, then renders later units of the
//! same sealed scene and recipe. Each unit is admitted separately (GPU slot
//! charged to the child); the residency permit stays with the lane. All
//! decisions are made here, outside the boundary. Any failure, malformed
//! receipt or frame, child exit, cancellation, timeout, pressure, nearly
//! spent CPU or memory budget, idle limit or offer end kills the whole job.
//! A reused lane that dies at its budget yields the unit instead of failing
//! it; a cold lane's failure is reported as before.
//!
//! The one exception to the offer end: after a clean release of a standard
//! sequence offer the worker may keep the lane parked (see
//! `Renderer::carries`). A later offer on the same connection reaches it
//! only if the worker hands over the very same spool handle, which it does
//! only after the descriptor, re-hashed scene bytes and recipe all match.
//! A freshly staged handle, even for identical bytes, never matches, so a
//! new connection or trust domain always starts cold.
use super::child::Done;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

/// Backstop for an idle lane between units. The offer end normally retires it first.
#[cfg(windows)]
const IDLE_LIMIT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(250);
/// Most recent receipts kept for `ba status` timings.
const HISTORY: usize = 48;

/// What the pool needs from a lane. `stop` may block until the tree is gone.
pub(super) trait Retained: Send + 'static {
    /// The lane's residency permit was asked to park or is contended.
    fn pressure(&self) -> bool;
    /// The child is alive and has budget for another unit.
    fn reusable(&self) -> bool;
    fn stop(self);
}

struct Slot<L> {
    idle: Option<L>,
    /// A lane is checked out for one unit and still owns its permit.
    out: bool,
    generation: u64,
    /// Bumped by every retirement. A unit that overlapped one never parks.
    retired: u64,
}

pub(super) struct Pool<L> {
    slot: Arc<Mutex<Slot<L>>>,
    pub history: Arc<Mutex<VecDeque<Done>>>,
}

impl<L> Default for Pool<L> {
    fn default() -> Self {
        Self {
            slot: Arc::new(Mutex::new(Slot {
                idle: None,
                out: false,
                generation: 0,
                retired: 0,
            })),
            history: Default::default(),
        }
    }
}

impl<L> Clone for Pool<L> {
    fn clone(&self) -> Self {
        Self {
            slot: self.slot.clone(),
            history: self.history.clone(),
        }
    }
}

/// One unit's claim on the pool. Records the retirement epoch the unit
/// started in and clears the checked-out mark when the unit ends.
pub(super) struct Out<L> {
    slot: Option<Arc<Mutex<Slot<L>>>>,
    epoch: u64,
}

impl<L> Drop for Out<L> {
    fn drop(&mut self) {
        if let Some(slot) = &self.slot {
            slot.lock().unwrap().out = false;
        }
    }
}

async fn stop<L: Retained>(lane: L) {
    // Waiting for a killed tree must not stall the broker's async workers.
    let _ = tokio::task::spawn_blocking(move || lane.stop()).await;
}

impl<L: Retained> Pool<L> {
    /// The lane (idle or checked out) still holds a residency permit.
    pub fn holds(&self) -> bool {
        let slot = self.slot.lock().unwrap();
        slot.idle.is_some() || slot.out
    }

    /// The idle lane's permit is wanted by someone else.
    pub fn pressure(&self) -> bool {
        self.slot
            .lock()
            .unwrap()
            .idle
            .as_ref()
            .is_some_and(L::pressure)
    }

    /// Checks out the idle lane only if `accept` (the same sealed job) holds and
    /// it is reusable without pressure. Any other idle lane is returned to stop.
    fn take(&self, accept: impl FnOnce(&L) -> bool) -> (Option<L>, Option<L>, Out<L>) {
        let mut slot = self.slot.lock().unwrap();
        let mut out = Out {
            slot: None,
            epoch: slot.retired,
        };
        let Some(lane) = slot.idle.take() else {
            return (None, None, out);
        };
        if accept(&lane) && !lane.pressure() && lane.reusable() {
            slot.out = true;
            out.slot = Some(self.slot.clone());
            (Some(lane), None, out)
        } else {
            (None, Some(lane), out)
        }
    }

    /// Parks a lane after a verified unit. A watchdog retires it on its own
    /// pressure, lost reuse, `external` pressure or after `limit` idle. If the
    /// pool was retired while the unit ran (offer end, disconnect), the lane
    /// is handed back to be stopped instead.
    #[must_use]
    fn park(
        &self,
        lane: L,
        unit: &Out<L>,
        external: impl Fn() -> bool + Send + 'static,
        limit: Duration,
    ) -> Option<L> {
        let (generation, previous) = {
            let mut slot = self.slot.lock().unwrap();
            if slot.retired != unit.epoch {
                return Some(lane);
            }
            slot.generation += 1;
            slot.out = false;
            (slot.generation, slot.idle.replace(lane))
        };
        let shared = self.slot.clone();
        tokio::spawn(async move {
            if let Some(previous) = previous {
                stop(previous).await;
            }
            let since = tokio::time::Instant::now();
            loop {
                tokio::time::sleep(POLL).await;
                let current = |slot: &Slot<L>| slot.generation == generation && slot.idle.is_some();
                let lane_stale = {
                    let slot = shared.lock().unwrap();
                    if !current(&slot) {
                        return;
                    }
                    slot.idle
                        .as_ref()
                        .is_some_and(|lane| lane.pressure() || !lane.reusable())
                };
                // Local inspection does I/O, so it runs without the pool lock.
                if !(lane_stale || since.elapsed() >= limit || external()) {
                    continue;
                }
                let lane = {
                    let mut slot = shared.lock().unwrap();
                    if !current(&slot) {
                        return;
                    }
                    slot.idle.take()
                };
                if let Some(lane) = lane {
                    stop(lane).await;
                }
                return;
            }
        });
        None
    }

    pub async fn retire(&self) {
        let lane = {
            let mut slot = self.slot.lock().unwrap();
            slot.retired += 1;
            slot.idle.take()
        };
        if let Some(lane) = lane {
            stop(lane).await;
        }
    }

    fn record(&self, done: Done) {
        let mut history = self.history.lock().unwrap();
        history.push_back(done);
        if history.len() > HISTORY {
            history.pop_front();
        }
    }
}

/// A lane serves only the exact spool handle and recipe it was started for.
/// Handle identity, not path or content, keys reuse: the worker keeps one
/// handle alive only within one connection and only for verified bytes.
#[cfg(any(windows, test))]
fn same_job(
    kept: (&Arc<tempfile::TempPath>, ba_farm::Recipe),
    offered: (&Arc<tempfile::TempPath>, ba_farm::Recipe),
) -> bool {
    Arc::ptr_eq(kept.0, offered.0) && kept.1 == offered.1
}

/// The child's receipt must name exactly the unit that was sent.
#[cfg(any(windows, test))]
fn receipt(unit: ba_farm::Unit, done: &Done) -> anyhow::Result<()> {
    anyhow::ensure!(
        done.unit == unit && done.ended_us >= done.started_us,
        "invalid retained receipt"
    );
    Ok(())
}

/// The returned PNG must declare exactly the recipe's output size.
#[cfg(any(windows, test))]
fn dimensions(png: &[u8], recipe: ba_farm::Recipe) -> anyhow::Result<()> {
    let declared = png.get(16..24).map(|ihdr| {
        [
            u32::from_be_bytes([ihdr[0], ihdr[1], ihdr[2], ihdr[3]]),
            u32::from_be_bytes([ihdr[4], ihdr[5], ihdr[6], ihdr[7]]),
        ]
    });
    anyhow::ensure!(
        declared.is_some() && declared == recipe.dimensions(),
        "retained frame has the wrong dimensions"
    );
    Ok(())
}

/// How a unit's exchange with its child ended.
#[cfg(any(windows, test))]
enum Exchange {
    Done(Done),
    /// Cancellation or permit pressure.
    Stopped,
    /// No valid receipt: the pipe failed or the child exited.
    Lost(anyhow::Error),
}

/// The result of a unit that did not finish. A reused lane (it served
/// earlier units of this offer) that lost its child at its certified budget
/// yields; it is never a success. Everything else fails as before.
#[cfg(any(windows, test))]
fn unfinished<T>(
    outcome: anyhow::Result<Exchange>,
    exhausted: bool,
    served: u32,
) -> anyhow::Result<Option<T>> {
    match outcome {
        Ok(Exchange::Stopped) => Ok(None),
        Ok(Exchange::Lost(_)) if exhausted && served > 0 => Ok(None),
        Ok(Exchange::Lost(error)) | Err(error) => Err(error),
        Ok(Exchange::Done(done)) => Err(anyhow::anyhow!(
            "unchecked retained receipt for frame {}",
            done.unit.frame
        )),
    }
}

#[cfg(windows)]
pub(super) use native::{Context, Lane};

#[cfg(windows)]
mod native {
    use super::{super::child::Task, *};
    use anyhow::{Context as _, Result, anyhow, ensure};
    use ba_farm::{
        CancellationToken, Device, Recipe,
        sandbox::windows::{Channel, Health, Job},
    };
    use ba_protocol::BaConfig;
    use ba_supervisor::{Permit, gpu_slot};
    use std::{
        fs,
        io::Write,
        path::PathBuf,
        sync::atomic::{AtomicBool, Ordering},
    };

    /// A unit needs at most this long once admitted, like a single-use child.
    const UNIT_LIMIT: Duration = Duration::from_secs(600);
    /// Same bound as the task frame and the Metal receipt.
    const REPLY_BYTES: usize = 2048;

    pub(in super::super) struct Context {
        pub config: BaConfig,
        pub state: PathBuf,
        pub exe: PathBuf,
        pub device: Device,
        pub running: Arc<AtomicBool>,
        pub demand: fs::File,
    }

    /// Field order is teardown order: the job (and its whole tree) dies
    /// before the pipes close, the permit returns and the scratch goes.
    pub(in super::super) struct Lane {
        job: Job,
        channel: Option<Channel>,
        permit: Permit,
        scene: Arc<tempfile::TempPath>,
        recipe: Recipe,
        /// Units completed on this child.
        served: u32,
        _scratch: tempfile::TempDir,
    }

    impl Retained for Lane {
        fn pressure(&self) -> bool {
            self.permit.requested() || self.permit.contended()
        }
        fn reusable(&self) -> bool {
            self.channel.is_some() && self.job.reusable().unwrap_or(false)
        }
        fn stop(mut self) {
            let _ = self.job.kill();
        }
    }

    impl Lane {
        async fn cold(
            cx: &Context,
            scene: &Arc<tempfile::TempPath>,
            recipe: Recipe,
            stop: &CancellationToken,
        ) -> Result<Option<Self>> {
            let prefix = ba_supervisor::gpu_slot_prefix(&cx.config);
            let Some(permit) =
                Permit::try_acquire_idle_capacity(cx.config.max_gpu_sessions, &prefix)
                    .map_err(anyhow::Error::msg)?
            else {
                return Ok(None);
            };
            // Staging owns this permit; it is not local pressure.
            cx.running.store(true, Ordering::Release);
            let scratch = super::super::scratch::create(&cx.state)?;
            let output = scratch.path().join("out");
            let (exe, input, device) = (cx.exe.clone(), scene.to_path_buf(), cx.device);
            // Staging the private DLL tree can take seconds. Keep the control
            // runtime free for heartbeats and cancellation.
            let job = tokio::task::spawn_blocking(move || {
                fs::create_dir(&output)?;
                let lib = blender_sys::loaded_lib_path();
                Job::spawn_retained(
                    &exe,
                    lib.parent().context("runtime")?,
                    &input,
                    &output,
                    device,
                )
            })
            .await??;
            let lane = Self {
                job,
                channel: None,
                permit,
                scene: scene.clone(),
                recipe,
                served: 0,
                _scratch: scratch,
            };
            // The suspended child never runs if the lease ended during staging.
            if stop.is_cancelled() {
                super::stop(lane).await;
                return Ok(None);
            }
            Ok(Some(lane))
        }

        fn serves(&self, scene: &Arc<tempfile::TempPath>, recipe: Recipe) -> bool {
            super::same_job((&self.scene, self.recipe), (scene, recipe))
        }

        /// `Ok(None)` is local priority, cancellation, pressure or a reused
        /// lane that ran out of budget (a yield, never a success). On every
        /// result but success the job is already dead when this returns.
        async fn unit(
            &mut self,
            cx: &Context,
            task: &Task,
            stop: &CancellationToken,
        ) -> Result<Option<(Vec<u8>, Done)>> {
            let frame = ba_protocol::encode_frame(task)?;
            let Some(slot) = gpu_slot::farm_try_acquire(&cx.config, true, self.job.id())
                .map_err(anyhow::Error::msg)?
            else {
                self.job.kill()?;
                return Ok(None);
            };
            cx.running.store(true, Ordering::Release);
            let channel = match self.channel.take() {
                Some(channel) => channel,
                None => match self.job.resume() {
                    Ok(channel) => channel,
                    Err(error) => {
                        self.job.kill()?;
                        return Err(error);
                    }
                },
            };
            let mut exchange = tokio::task::spawn_blocking(move || {
                let mut channel = channel;
                let result = (|| -> Result<Done> {
                    channel.tasks.write_all(&frame)?;
                    ba_protocol::read_frame_with_limit(&mut channel.replies, REPLY_BYTES)?
                        .context("render child closed its reply pipe")
                })();
                (channel, result)
            });
            // The process handle, not the pipe, decides whether the child
            // lives: a descendant holding the reply handle cannot stall this.
            let mut tick = tokio::time::interval(POLL);
            let deadline = tokio::time::sleep(UNIT_LIMIT);
            tokio::pin!(deadline);
            let result = loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => break Ok(Exchange::Stopped),
                    _ = tick.tick() => {
                        if self.pressure() {
                            break Ok(Exchange::Stopped);
                        }
                        if !self.job.running() {
                            break Ok(Exchange::Lost(anyhow!("render child exited without a receipt")));
                        }
                    }
                    _ = &mut deadline => break Err(anyhow!("retained render timeout")),
                    joined = &mut exchange => break Ok(match joined {
                        Ok((channel, Ok(done))) => {
                            self.channel = Some(channel);
                            Exchange::Done(done)
                        }
                        Ok((_, Err(error))) => Exchange::Lost(error),
                        Err(error) => Exchange::Lost(error.into()),
                    }),
                }
            };
            // A receipt from a child that then died (for example at a job
            // limit) is not a successful unit.
            let result = match result {
                Ok(Exchange::Done(_)) if !self.job.running() => Ok(Exchange::Lost(anyhow!(
                    "render child exited after its receipt"
                ))),
                other => other,
            };
            let done = match result {
                Ok(Exchange::Done(done)) => done,
                other => {
                    // Classify before the kill, which ends the job's accounting.
                    let exhausted = matches!(
                        self.job.health(),
                        Ok(Health::Spent | Health::Exited { spent: true })
                    );
                    // Killing the job breaks the reply pipe, which ends the
                    // detached exchange. The slot is released only after.
                    self.job.kill()?;
                    drop(slot);
                    return unfinished(other, exhausted, self.served);
                }
            };
            drop(slot);
            receipt(task.unit, &done)?;
            let png = self.job.take_frame()?;
            dimensions(&png, task.recipe)?;
            self.served += 1;
            Ok(Some((png, done)))
        }
    }

    impl Pool<Lane> {
        /// Renders one unit of a prepared offer on its retained lane, starting
        /// it cold when there is none for this exact sealed scene and recipe.
        pub async fn unit(
            &self,
            cx: Context,
            scene: Arc<tempfile::TempPath>,
            task: Task,
            stop: CancellationToken,
        ) -> Result<Option<Vec<u8>>> {
            ensure!(
                task.retain && !task.probe && task.recipe.device == cx.device,
                "not a retained unit"
            );
            ensure!(cx.device != Device::Cpu, "the CPU lane is never retained");
            let (reuse, previous, out) = self.take(|lane| lane.serves(&scene, task.recipe));
            if let Some(previous) = previous {
                super::stop(previous).await;
            }
            let mut lane = match reuse {
                Some(lane) => {
                    cx.running.store(true, Ordering::Release);
                    lane
                }
                None => match Lane::cold(&cx, &scene, task.recipe, &stop).await? {
                    Some(lane) => lane,
                    None => return Ok(None),
                },
            };
            match lane.unit(&cx, &task, &stop).await {
                // A completed unit on a child that is now near its budget is
                // kept; the child is not.
                Ok(Some((png, done))) if !lane.reusable() => {
                    self.record(done);
                    super::stop(lane).await;
                    Ok(Some(png))
                }
                Ok(Some((png, done))) => {
                    self.record(done);
                    let Context {
                        config,
                        demand,
                        device,
                        ..
                    } = cx;
                    let refused = self.park(
                        lane,
                        &out,
                        move || {
                            ba_supervisor::farm::local_priority(&demand)
                                || gpu_slot::farm_pressure(&config, true)
                                || !ba_farm::sandbox::available(device)
                        },
                        IDLE_LIMIT,
                    );
                    if let Some(lane) = refused {
                        super::stop(lane).await;
                    }
                    Ok(Some(png))
                }
                other => {
                    super::stop(lane).await;
                    other.map(|result| result.map(|(png, _)| png))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ba_farm::{Device, Recipe, Unit};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Clone, Default)]
    struct Probe {
        pressure: Arc<AtomicBool>,
        spent: Arc<AtomicBool>,
        stopped: Arc<AtomicUsize>,
    }

    struct Fake {
        job: u32,
        probe: Probe,
    }

    impl Retained for Fake {
        fn pressure(&self) -> bool {
            self.probe.pressure.load(Ordering::SeqCst)
        }
        fn reusable(&self) -> bool {
            !self.probe.spent.load(Ordering::SeqCst)
        }
        fn stop(self) {
            self.probe.stopped.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn lane(job: u32) -> (Fake, Probe) {
        let probe = Probe::default();
        (
            Fake {
                job,
                probe: probe.clone(),
            },
            probe,
        )
    }

    async fn eventually(check: impl Fn() -> bool) -> bool {
        for _ in 0..40 {
            if check() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        check()
    }

    const LONG: Duration = Duration::from_secs(3600);

    /// Parks a lane as a unit that started in the current retirement epoch.
    fn park(
        pool: &Pool<Fake>,
        lane: Fake,
        external: impl Fn() -> bool + Send + 'static,
        limit: Duration,
    ) {
        let unit = Out {
            slot: None,
            epoch: pool.slot.lock().unwrap().retired,
        };
        assert!(pool.park(lane, &unit, external, limit).is_none());
    }

    #[tokio::test]
    async fn retirement_during_a_unit_never_parks_its_lane() {
        let pool = Pool::default();
        let (first, probe) = lane(1);
        park(&pool, first, || false, LONG);
        let (reuse, _, out) = pool.take(|_: &Fake| true);
        // The offer ended (or the connection dropped) while the unit ran.
        pool.retire().await;
        assert_eq!(probe.stopped.load(Ordering::SeqCst), 0);
        let refused = pool.park(reuse.unwrap(), &out, || false, LONG);
        assert_eq!(refused.map(|lane| lane.job), Some(1));
        drop(out);
        assert!(!pool.holds());
        let (second, _) = lane(2);
        park(&pool, second, || false, LONG);
        assert!(
            pool.holds(),
            "a unit started after retirement parks normally"
        );
        pool.retire().await;
    }

    #[tokio::test]
    async fn lane_is_reused_only_for_its_sealed_job_without_pressure() {
        let pool = Pool::default();
        let (first, probe) = lane(1);
        park(&pool, first, || false, LONG);
        assert!(pool.holds());
        let (reuse, previous, out) = pool.take(|lane: &Fake| lane.job == 1);
        assert_eq!(reuse.as_ref().map(|lane| lane.job), Some(1));
        assert!(previous.is_none());
        assert!(pool.holds(), "a checked-out lane still holds its permit");
        drop(out);
        assert!(!pool.holds());

        park(&pool, reuse.unwrap(), || false, LONG);
        let (reuse, previous, _out) = pool.take(|lane: &Fake| lane.job == 2);
        assert!(
            reuse.is_none(),
            "a different sealed job never reuses a lane"
        );
        assert_eq!(previous.map(|lane| lane.job), Some(1));
        assert!(!pool.holds());

        for flag in [&probe.pressure, &probe.spent] {
            let again = Fake {
                job: 1,
                probe: probe.clone(),
            };
            flag.store(true, Ordering::SeqCst);
            park(&pool, again, || false, LONG);
            let (reuse, previous, _out) = pool.take(|lane: &Fake| lane.job == 1);
            assert!(reuse.is_none() && previous.is_some());
            flag.store(false, Ordering::SeqCst);
        }
        let (reuse, previous, _out) = pool.take(|_: &Fake| true);
        assert!(
            reuse.is_none() && previous.is_none(),
            "an empty pool starts cold"
        );
    }

    #[tokio::test]
    async fn idle_lane_retires_on_pressure_spent_budget_or_idle_limit() {
        let pool = Pool::default();
        let external = Arc::new(AtomicBool::new(false));
        let (first, probe) = lane(1);
        let signal = external.clone();
        park(&pool, first, move || signal.load(Ordering::SeqCst), LONG);
        assert!(!pool.pressure());
        external.store(true, Ordering::SeqCst);
        assert!(eventually(|| probe.stopped.load(Ordering::SeqCst) == 1).await);
        assert!(!pool.holds());

        let (second, probe) = lane(2);
        probe.pressure.store(true, Ordering::SeqCst);
        park(&pool, second, || false, LONG);
        assert!(pool.pressure(), "a parked lane reports its permit pressure");
        assert!(eventually(|| probe.stopped.load(Ordering::SeqCst) == 1).await);

        let (third, probe) = lane(3);
        park(&pool, third, || false, LONG);
        probe.spent.store(true, Ordering::SeqCst);
        assert!(eventually(|| probe.stopped.load(Ordering::SeqCst) == 1).await);

        let (fourth, probe) = lane(4);
        park(&pool, fourth, || false, Duration::from_millis(300));
        assert!(eventually(|| probe.stopped.load(Ordering::SeqCst) == 1).await);
        assert!(!pool.holds());
    }

    #[tokio::test]
    async fn watchdog_never_stops_a_checked_out_or_reparked_lane() {
        let pool = Pool::default();
        let external = Arc::new(AtomicBool::new(false));
        let (first, probe) = lane(1);
        let signal = external.clone();
        park(&pool, first, move || signal.load(Ordering::SeqCst), LONG);
        let (reuse, _, out) = pool.take(|_: &Fake| true);
        external.store(true, Ordering::SeqCst);
        tokio::time::sleep(POLL * 3).await;
        assert_eq!(probe.stopped.load(Ordering::SeqCst), 0);
        assert!(pool.park(reuse.unwrap(), &out, || false, LONG).is_none());
        drop(out);
        assert!(
            pool.holds(),
            "dropping the unit guard after parking keeps the lane"
        );
        tokio::time::sleep(POLL * 3).await;
        assert_eq!(probe.stopped.load(Ordering::SeqCst), 0);
        pool.retire().await;
        pool.retire().await;
        assert_eq!(probe.stopped.load(Ordering::SeqCst), 1);
        assert!(!pool.holds());
    }

    #[tokio::test]
    async fn parking_over_an_idle_lane_stops_the_old_one() {
        let pool = Pool::default();
        let (first, old) = lane(1);
        let (second, new) = lane(2);
        park(&pool, first, || false, LONG);
        park(&pool, second, || false, LONG);
        assert!(eventually(|| old.stopped.load(Ordering::SeqCst) == 1).await);
        assert_eq!(new.stopped.load(Ordering::SeqCst), 0);
        pool.retire().await;
        assert_eq!(new.stopped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn only_a_reused_lane_at_its_budget_yields_a_lost_unit() {
        let lost = || Ok(Exchange::Lost(anyhow::anyhow!("pipe closed")));
        let yields = |outcome, exhausted, served| {
            matches!(unfinished::<()>(outcome, exhausted, served), Ok(None))
        };
        assert!(yields(Ok(Exchange::Stopped), false, 0));
        assert!(yields(lost(), true, 1));
        assert!(
            !yields(lost(), true, 0),
            "a cold lane's failure is reported"
        );
        assert!(!yields(lost(), false, 3), "an ordinary failure is reported");
        assert!(!yields(Err(anyhow::anyhow!("timeout")), true, 3));
        let done = Done {
            unit: Unit {
                ordinal: 0,
                frame: 1,
                recipe_index: 0,
            },
            started_us: 1,
            ended_us: 2,
        };
        assert!(!yields(Ok(Exchange::Done(done)), true, 3));
    }

    #[test]
    fn timings_keep_only_recent_receipts() {
        let pool = Pool::<Fake>::default();
        for frame in 0..HISTORY as i32 + 5 {
            pool.record(Done {
                unit: Unit {
                    ordinal: frame as u32,
                    frame,
                    recipe_index: 0,
                },
                started_us: 1,
                ended_us: 2,
            });
        }
        let history = pool.history.lock().unwrap();
        assert_eq!(history.len(), HISTORY);
        assert_eq!(history.front().map(|done| done.unit.frame), Some(5));
    }

    fn recipe() -> Recipe {
        Recipe {
            product: ba_protocol::farm::Product::Sequence,
            device: Device::Optix,
            width: 200,
            height: 100,
            percentage: 50,
            samples: 16,
        }
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        bytes
    }

    #[test]
    fn only_the_same_kept_handle_and_recipe_reach_a_parked_lane() {
        let dir = tempfile::tempdir().unwrap();
        let handle = || {
            let path = tempfile::NamedTempFile::new_in(dir.path())
                .unwrap()
                .into_temp_path();
            std::fs::write(&path, b"identical sealed bytes").unwrap();
            Arc::new(path)
        };
        let kept = handle();
        assert!(same_job((&kept, recipe()), (&kept.clone(), recipe())));
        // A re-staged copy of the very same bytes (another offer that was
        // not carried, or another connection) never meets the lane.
        let fresh = handle();
        assert!(!same_job((&kept, recipe()), (&fresh, recipe())));
        for changed in [
            Recipe {
                samples: 17,
                ..recipe()
            },
            Recipe {
                product: ba_protocol::farm::Product::Tile,
                ..recipe()
            },
            Recipe {
                device: Device::Cuda,
                ..recipe()
            },
        ] {
            assert!(!same_job((&kept, recipe()), (&kept, changed)));
        }
    }

    #[tokio::test]
    async fn a_carried_lane_survives_between_offers_until_any_retirement() {
        // No offer-end retirement: the next identical offer takes the lane.
        let pool = Pool::default();
        let (first, probe) = lane(1);
        park(&pool, first, || false, LONG);
        tokio::time::sleep(POLL * 2).await;
        let (reuse, previous, out) = pool.take(|lane: &Fake| lane.job == 1);
        assert!(reuse.is_some() && previous.is_none());
        assert!(pool.park(reuse.unwrap(), &out, || false, LONG).is_none());
        drop(out);
        // A different offer (or pressure, disconnect, failure) retires it.
        let (reuse, previous, _out) = pool.take(|lane: &Fake| lane.job == 2);
        assert!(reuse.is_none());
        if let Some(previous) = previous {
            previous.stop();
        }
        assert_eq!(probe.stopped.load(Ordering::SeqCst), 1);
        assert!(!pool.holds());
    }

    #[test]
    fn receipt_and_frame_must_match_the_sent_unit_and_recipe() {
        let unit = Unit {
            ordinal: 3,
            frame: 7,
            recipe_index: 0,
        };
        let done = |unit, started_us, ended_us| Done {
            unit,
            started_us,
            ended_us,
        };
        assert!(receipt(unit, &done(unit, 5, 9)).is_ok());
        assert!(receipt(unit, &done(unit, 9, 5)).is_err());
        let other = Unit { frame: 8, ..unit };
        assert!(receipt(unit, &done(other, 5, 9)).is_err());

        assert!(dimensions(&png(100, 50), recipe()).is_ok());
        assert!(dimensions(&png(200, 100), recipe()).is_err());
        assert!(dimensions(&png(100, 50)[..20], recipe()).is_err());
        let invalid = Recipe {
            percentage: 0,
            ..recipe()
        };
        assert!(dimensions(&png(100, 50), invalid).is_err());
    }
}
