//! The home broker is the only authority over a run. The trust record, peer
//! epochs, scheduling transitions and the final durable receipt share a fence.
//! No application-visible task or destination crosses this boundary.
use crate::{
    CancellationToken, Device, Hash, Id, Unit,
    invite::Invite,
    journal::{Journal, Receipt},
    leases::{Lease, Owner},
    manifest::Manifest,
    png, random,
    scheduler::Scheduler,
    sha256,
    transfer::{MAX_IMAGE, MAX_SCENE},
    trust::Trust,
};
use anyhow::{Context, Result, bail, ensure};
use ba_protocol::farm::{Calibration, Placement, RemoteReceipt, RunSpec};
use iroh::{EndpointAddr, EndpointId, endpoint::Connection};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, Semaphore};

/// A release/build fence and a separately certified render cohort.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cohort {
    pub abi: Hash,
    pub profile: Hash,
    pub device: Device,
}

impl Cohort {
    /// This reserved profile can participate only as a mixed GPU lane.
    pub const UNKNOWN_GPU: Hash = [0xff; 32];

    fn exact(self, other: Self) -> bool {
        self == other && self.profile != Self::UNKNOWN_GPU
    }

    pub fn valid(&self) -> bool {
        self.abi != [0; 32] && self.profile != [0; 32]
    }
}

#[test]
fn unknown_adapters_cannot_match_even_each_other() {
    let unknown = Cohort {
        abi: [1; 32],
        profile: Cohort::UNKNOWN_GPU,
        device: Device::Optix,
    };
    let root = tempfile::tempdir().unwrap();
    let trust = Trust::open(&root.path().join("home"), crate::trust::Role::Home).unwrap();
    let home = Home::new(trust, root.path().join("runs"), vec![unknown]).unwrap();
    assert!(!home.exact(unknown, Device::Optix));
    assert!(!home.matches(unknown, Device::Optix));
    let mixed = home.with_mixed_gpu_profiles(true);
    assert!(mixed.matches(unknown, Device::Optix));
    assert!(!mixed.exact(unknown, Device::Optix));
}

const LOCAL: Owner = Owner::HOME;

/// How long a remote-first unit waits for a worker's lease before home renders it: the
/// staging budget a worker gets to receive this scene. Bounded by the scene envelope.
pub fn remote_wait(scene_bytes: u64) -> Duration {
    Duration::from_millis(crate::transfer::staging_ms(scene_bytes).into())
}
const MAX_RUNS: usize = 16;
const MAX_PEERS: usize = 32;
const HISTORY: usize = 8;

/// Why a [`Placement::Batch`] run stopped without rendering anything at home. The detail
/// always has a `reason`, plus the bound `worker` and the `verified`/`total` counts.
#[derive(Debug)]
pub struct Failure(pub Value);

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "remote batch failed: {}",
            self.0["reason"].as_str().unwrap_or("unknown")
        )
    }
}

impl std::error::Error for Failure {}

/// A worker returned bytes or a receipt that fail verification (a corrupt chunk, a wrong
/// table or image, an undecodable PNG), as opposed to a lost connection or a stale lease.
#[derive(Debug)]
pub(crate) struct Invalid(pub &'static str);

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid worker result: {}", self.0)
    }
}

impl std::error::Error for Invalid {}

impl Invalid {
    /// Whether `error` (or anything it wraps) is a verification failure.
    pub(crate) fn caused(error: &anyhow::Error) -> bool {
        error.chain().any(|cause| cause.is::<Self>())
    }
}

pub(crate) struct Bundle {
    pub scene: Arc<dyn AsRef<[u8]> + Send + Sync>,
    pub manifest: Manifest,
    pub descriptor: Vec<u8>,
    pub digest: Hash,
}

impl Bundle {
    pub fn for_device(self: &Arc<Self>, device: Device) -> Result<Arc<Self>> {
        if device == self.manifest.recipe.device {
            return Ok(self.clone());
        }
        let mut manifest = self.manifest.clone();
        manifest.recipe.device = device;
        let descriptor = manifest.encode()?;
        Ok(Arc::new(Self {
            scene: self.scene.clone(),
            manifest,
            digest: sha256(&descriptor),
            descriptor,
        }))
    }
}

struct Probe {
    slot: u32,
    device: Device,
    scheduler: Scheduler,
    metrics: Option<png::Metrics>,
}

/// Never wait on this per-run disk lock while holding the broker lock.
/// An in-progress blocking read/write keeps the files alive after cancellation.
struct RunJournal(Mutex<Option<Journal>>);

impl RunJournal {
    fn access<T>(&self, f: impl FnOnce(&mut Journal) -> Result<T>) -> Result<T> {
        let mut journal = self.0.lock().expect("run journal poisoned");
        f(journal.as_mut().expect("live journal"))
    }
}

impl Drop for RunJournal {
    fn drop(&mut self) {
        if let Some(journal) = self.0.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = journal.cleanup();
        }
    }
}

pub(crate) struct Run {
    pub id: Id,
    pub generation: Id,
    pub spec: RunSpec,
    pub bundle: Arc<Bundle>,
    pub scheduler: Scheduler,
    pub cancel: CancellationToken,
    pub declined: BTreeSet<Hash>,
    pub refusal: Option<Value>,
    last_committed: Option<i32>,
    pub input: u64,
    pub hits: u64,
    pub output: u64,
    pub relay: Arc<std::sync::atomic::AtomicU64>,
    journal: Arc<RunJournal>,
    receipts: VecDeque<(u32, u64)>,
    pub local_count: u32,
    probes: BTreeMap<Owner, Probe>,
    mixed: Option<Device>,
    trace: VecDeque<Value>,
    pub started: Instant,
    pub local_frame: Option<i32>,
    contributors: BTreeMap<Hash, u32>,
    /// A [`Placement::Remote`] run withholds its unit from home until this
    /// deadline, unless no worker can take it or a worker already tried.
    remote_until: Option<Instant>,
    /// The worker that committed a [`Placement::Remote`] unit.
    remote: Option<RemoteReceipt>,
    /// The one connection a [`Placement::Batch`] run may lease to, chosen at start.
    bound: Option<Owner>,
    /// A batch stopped on its own failure (its `refusal` says why), not on cancellation.
    failed: bool,
}

impl Run {
    /// Whether a worker gets this run's units first, without a shared-frame
    /// comparison or a transfer estimate. Only an explicit request: one
    /// still, or a remote-only batch.
    pub(crate) fn remote_first(&self) -> bool {
        self.spec.placement != Placement::Shared
    }

    /// Home never renders a unit of this run.
    pub(crate) fn remote_only(&self) -> bool {
        self.spec.placement.remote_only()
    }

    /// A remote-first unit's wait for a worker lease is over: only home may take it.
    pub(crate) fn remote_expired(&self, now: Instant) -> bool {
        self.remote_until.is_some_and(|until| now >= until)
    }

    /// Each new negotiated profile first computes the *same* reference
    /// ordinal as home. Its receipt is durable but in a disjoint journal
    /// namespace. It never advances public progress or replaces home pixels.
    pub(crate) fn pull(
        &mut self,
        owner: Owner,
        device: Device,
        calibrate: bool,
        lanes: usize,
        now: Instant,
    ) -> Result<Option<Lease>> {
        if self.declined.contains(&owner.peer) || !self.scheduler.can_delegate() {
            return Ok(None);
        }
        // Past the wait, home owns a remote-first unit: a late worker lease would
        // extend the caller's bounded wait by a whole unit.
        if self.remote_expired(now) {
            return Ok(None);
        }
        if calibrate {
            if !self.probes.contains_key(&owner) {
                ensure!(
                    self.probes.len() < MAX_PEERS,
                    "too many calibration attempts"
                );
                let slot = u32::MAX - self.probes.len() as u32;
                self.probes.insert(
                    owner,
                    Probe {
                        slot,
                        device,
                        scheduler: Scheduler::new(&self.spec.frames[..1], 1)?,
                        metrics: None,
                    },
                );
            }
            let probe = self.probes.get_mut(&owner).context("missing calibration")?;
            match probe.metrics {
                None => return Ok(probe.scheduler.pull(owner, 1, now)),
                Some(m) if !m.passes(self.spec.calibration) => return Ok(None),
                Some(_) => {}
            }
        }
        let lease = self.scheduler.pull_remote(owner, lanes, now);
        // A batch's wait covers only time its worker holds nothing; it re-arms
        // on the next poll after this lease ends.
        if lease.is_some() && self.remote_only() {
            self.remote_until = None;
        }
        Ok(lease)
    }

    pub(crate) fn probing(&self, owner: Owner) -> bool {
        self.probes.get(&owner).is_some_and(|p| p.metrics.is_none())
    }

    /// A yielded probe can retry until its own budget is spent. Fence
    /// the peer for this run before it advertises credit again, even on
    /// a new connection. The main frame queue still belongs to all lanes.
    pub(crate) fn release(&mut self, owner: Owner) {
        let probing = self.probing(owner);
        let scheduler = self.authority_mut(owner);
        scheduler.release(owner);
        if probing && scheduler.failed() {
            self.declined.insert(owner.peer);
        }
    }

    pub(crate) fn authority(&self, owner: Owner) -> &Scheduler {
        match self.probes.get(&owner) {
            Some(p) if p.metrics.is_none() => &p.scheduler,
            _ => &self.scheduler,
        }
    }
    pub(crate) fn authority_mut(&mut self, owner: Owner) -> &mut Scheduler {
        match self.probes.get_mut(&owner) {
            Some(p) if p.metrics.is_none() => &mut p.scheduler,
            _ => &mut self.scheduler,
        }
    }

    fn unit(&self, ordinal: u32) -> Unit {
        Unit {
            ordinal,
            frame: self.spec.frames[ordinal as usize],
            recipe_index: 0,
        }
    }

    fn summary(&self) -> Value {
        let probes:Vec<_>=self.probes.values().filter_map(|p| p.metrics.map(|m|json!({
            "device":p.device.backend(),"frame":self.spec.frames[0],"mae_milli":m.mae_milli,"max":m.max,
            "p99_99":m.p99_99,"outliers_gt32":m.outliers_gt32,"accepted":m.passes(self.spec.calibration)
        }))).collect();
        let lanes: Vec<_> = self
            .contributors
            .iter()
            .map(|(peer, count)| {
                json!({
                    "id":hex::encode(peer),"verified":count
                })
            })
            .collect();
        json!({
            "session":self.spec.session, "job":self.spec.job,
            "stage":if self.scheduler.complete() {"complete"} else if self.failed {"failed"} else if self.cancel.is_cancelled() {"cancelled"} else {"render"},
            "verified":self.scheduler.verified(), "total":self.spec.frames.len(),
            "in_flight":self.scheduler.in_flight(), "retries":self.scheduler.retries(),
            "input_bytes_sent":self.input, "cache_hit_bytes":self.hits,
            "output_bytes":self.output, "eta_s":self.scheduler.eta_s(),
            "relay_bytes":self.relay.load(std::sync::atomic::Ordering::Relaxed),
            "ineligibility":self.refusal, "last_committed_frame":self.last_committed,
            "home_frames":self.local_count,"lanes":lanes,
            "cycles":self.spec.recipe.device.backend(), "calibration":probes,
            // A remote-first run never compares pixels, whatever the caller sent.
            "farm_calibration":if self.remote_first() {Calibration::Off} else {self.spec.calibration},
            "placement":self.spec.placement,
            "worker":self.bound.and_then(|o| EndpointId::from_bytes(&o.peer).ok()).map(|id| id.to_string()),
            "provenance":self.trace,
        })
    }
}

/// A live connection provides path observations and an EOF/revocation
/// fence. Only Tear can drive those events in a deterministic order.
pub(crate) enum PeerLink {
    Quic(Connection),
    #[cfg(feature = "test-hooks")]
    Controlled,
}

impl PeerLink {
    pub fn path(&self) -> (&'static str, Option<Duration>) {
        match self {
            Self::Quic(conn) => crate::endpoint::path(conn),
            #[cfg(feature = "test-hooks")]
            Self::Controlled => ("direct", Some(Duration::ZERO)),
        }
    }

    fn open(&self) -> bool {
        match self {
            Self::Quic(conn) => conn.close_reason().is_none(),
            #[cfg(feature = "test-hooks")]
            Self::Controlled => true,
        }
    }

    pub fn close(&self, code: u32, reason: &[u8]) {
        match self {
            Self::Quic(conn) => conn.close(code.into(), reason),
            #[cfg(feature = "test-hooks")]
            Self::Controlled => (),
        }
    }
}

pub(crate) struct Peer {
    pub owner: Owner,
    pub conn: PeerLink,
    pub cohort: Cohort,
    pub state: &'static str,
    pub reason: Option<&'static str>,
    pub leased: Vec<i32>,
    pub hits: u64,
    pub input: u64,
    pub last_scene: Option<Hash>,
}

pub(crate) struct State {
    pub trust: Trust,
    pub peers: BTreeMap<EndpointId, Peer>,
    pub handshakes: BTreeSet<EndpointId>,
    uploads: usize,
    pub runs: BTreeMap<Id, Run>,
    pub order: VecDeque<Id>,
    pub history: VecDeque<Value>,
    pub reason: Option<&'static str>,
}

type CheckGrant = dyn Fn(&str, Id) -> bool + Send + Sync;
type Decode = dyn Fn(&[u8], [u32; 2]) -> Result<Vec<u8>> + Send + Sync;

pub(crate) struct Shared {
    state: Mutex<State>,
    dir: PathBuf,
    pub cohorts: Vec<Cohort>,
    mixed_cpu: bool,
    mixed_gpu: bool,
    pub changed: Notify,
    pub handshakes: Semaphore,
    pub check: Box<CheckGrant>,
    decode: Box<Decode>,
    upgrading: Box<dyn Fn() -> bool + Send + Sync>,
    #[cfg(feature = "test-hooks")]
    pub clock: Option<Mutex<Instant>>,
}

#[derive(Clone)]
pub struct Home(pub(crate) Arc<Shared>);

/// Hold the drain fence through registration or the fallback reply.
pub struct Upload<'a>(&'a Home);

impl Drop for Upload<'_> {
    fn drop(&mut self) {
        self.0.lock().uploads -= 1;
        self.0.0.changed.notify_waiters();
    }
}

impl Home {
    pub fn new(trust: Trust, dir: PathBuf, cohorts: Vec<Cohort>) -> Result<Self> {
        ensure!(
            !cohorts.is_empty() && cohorts.iter().all(Cohort::valid),
            "unknown build"
        );
        Ok(Self(Arc::new(Shared {
            state: Mutex::new(State {
                trust,
                peers: BTreeMap::new(),
                handshakes: BTreeSet::new(),
                uploads: 0,
                runs: BTreeMap::new(),
                order: VecDeque::new(),
                history: VecDeque::new(),
                reason: None,
            }),
            dir,
            cohorts,
            mixed_cpu: false,
            mixed_gpu: false,
            changed: Notify::new(),
            handshakes: Semaphore::new(MAX_PEERS),
            check: Box::new(|_, _| true),
            decode: Box::new(png::canonical),
            upgrading: Box::new(|| false),
            #[cfg(feature = "test-hooks")]
            clock: None,
        })))
    }

    pub(crate) fn now(&self) -> Instant {
        #[cfg(feature = "test-hooks")]
        if let Some(clock) = &self.0.clock {
            return *clock.lock().unwrap();
        }
        Instant::now()
    }

    /// Heterogeneous preview rendering is an explicit local policy. It
    /// never admits a CPU/GPU conversion or a different release ABI.
    pub fn with_mixed_profiles(mut self, enabled: bool) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("configure before sharing")
            .mixed_cpu = enabled;
        self.with_mixed_gpu_profiles(enabled)
    }

    /// GPU sequence calibration can be enabled independently of CPU profiles.
    pub fn with_mixed_gpu_profiles(mut self, enabled: bool) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("configure before sharing")
            .mixed_gpu = enabled;
        self
    }

    pub fn exact(&self, peer: Cohort, requested: Device) -> bool {
        peer.device == requested && self.0.cohorts.iter().any(|ours| ours.exact(peer))
    }

    pub(crate) fn matches(&self, peer: Cohort, requested: Device) -> bool {
        let mixed = if requested == Device::Cpu {
            self.0.mixed_cpu
        } else {
            self.0.mixed_gpu
        };
        self.0.cohorts.iter().any(|home| {
            home.device == requested
                && (home.exact(peer)
                    || (mixed
                        && peer.valid()
                        && home.abi == peer.abi
                        && (home.device == Device::Cpu) == (peer.device == Device::Cpu)))
        })
    }

    /// Install the supervisor's generation lookup before registering the endpoint.
    pub fn with_generation_check(
        mut self,
        check: impl Fn(&str, Id) -> bool + Send + Sync + 'static,
    ) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("configure before sharing")
            .check = Box::new(check);
        self
    }

    /// The installed daemon uses a disposable decoder, separate from Blender.
    pub fn with_decoder(
        mut self,
        decode: impl Fn(&[u8], [u32; 2]) -> Result<Vec<u8>> + Send + Sync + 'static,
    ) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("configure before sharing")
            .decode = Box::new(decode);
        self
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().expect("farm authority poisoned")
    }

    /// The check must stay true once triggered. Serialize it with the run
    /// insertion below, so a draining broker cannot race a new render.
    pub fn with_upgrade_check(mut self, check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("configure before sharing")
            .upgrading = Box::new(check);
        self
    }

    pub fn reserve_upload(&self) -> Option<Upload<'_>> {
        let mut state = self.lock();
        if (self.0.upgrading)() {
            return None;
        }
        state.uploads += 1;
        Some(Upload(self))
    }

    pub fn upgrade_ready(&self) -> bool {
        let state = self.lock();
        (self.0.upgrading)() && state.uploads == 0 && state.runs.is_empty()
    }

    pub fn active(&self) -> bool {
        self.lock().trust.active()
    }

    /// Removing the last grant closes the endpoint immediately, but the
    /// owning actor can still finish reissued frames on its local lane.
    pub async fn drain(&self) {
        loop {
            let changed = self.0.changed.notified();
            let drained = {
                let s = self.lock();
                s.uploads == 0 && s.runs.is_empty()
            };
            if drained {
                break;
            }
            changed.await;
        }
    }
    pub fn id(&self) -> EndpointId {
        self.lock().trust.id()
    }

    pub fn host(
        &self,
        worker: EndpointId,
        generation: Id,
        addr: EndpointAddr,
    ) -> Result<Option<Invite>> {
        let mut s = self.lock();
        ensure!(
            addr.id == s.trust.id() && worker != addr.id,
            "invalid endpoint"
        );
        let invite = s.trust.host(worker, generation, addr)?;
        self.0.changed.notify_waiters();
        Ok(invite)
    }

    pub fn revoke(&self, id: &str) -> Result<bool> {
        let mut s = self.lock();
        if !s.trust.revoke(id)? {
            return Ok(false);
        }
        let removed: Vec<_> = s
            .peers
            .keys()
            .copied()
            .filter(|id| !s.trust.admitted(*id))
            .collect();
        for id in removed {
            if let Some(p) = s.peers.remove(&id) {
                for run in s.runs.values_mut() {
                    run.release(p.owner);
                }
                p.conn.close(2, b"revoked");
            }
        }
        self.0.changed.notify_waiters();
        Ok(true)
    }

    pub fn local_only(&self, reason: &str) {
        // Never copy arbitrary caller text (e.g. a local asset path) into status.
        const REASONS: &[&str] = &[
            "asset_outside_root",
            "abi_mismatch",
            "local_priority",
            "no_sandbox",
            "cache_full",
            "relay_budget",
            "unsupported_driver",
            "external_osl",
            "compositor_output",
            "simulation",
            "cache",
            "edit_buffers",
            "library_override",
            "missing_data",
            "dirty_image",
            "live_result",
            "media",
            "vse",
            "engine",
            "process_state",
            "render_running",
            "too_large",
            "png_settings",
            "fluid_staging_limit",
            "empty_export",
            "scene_changed",
            "exact_save_failed",
            "export_open_failed",
            "export_map_failed",
            "scene_action",
            "unverified_digest",
            "single_frame",
            "split_budget",
            "split_samples",
            "split_size",
            "split_unreadable",
            "compositor",
            "sequencer",
            "freestyle",
            "view_layers",
            "not_cycles",
            "unknown_device",
            "settings",
            "small",
            "preview",
            "warmup",
            "cameras",
            "overrides",
            "auto_camera",
            "border",
            "multiview",
            "session_not_granted",
            "worker_offline",
            "worker_busy",
            "no_compatible_worker",
            "broker_offline",
            "stale_broker",
            "broker_unavailable",
            "worker_unavailable",
        ];
        self.lock().reason = Some(
            REASONS
                .iter()
                .copied()
                .find(|r| *r == reason)
                .unwrap_or("local_only"),
        );
    }

    pub fn snapshot(&self) -> Value {
        let s = self.lock();
        let frames: Vec<_> = s.runs.values().filter_map(|r| r.local_frame).collect();
        let backend = s
            .runs
            .values()
            .next()
            .map(|r| r.spec.recipe.device)
            .or_else(|| self.0.cohorts.last().map(|c| c.device));
        let mut workers = vec![
            json!({"id":"home","state":if frames.is_empty(){"idle"}else{"rendering"},
            "leased":frames,"cycles":backend.map(Device::backend)}),
        ];
        for (id, p) in &s.peers {
            let (path, rtt) = p.conn.path();
            workers.push(json!({
                "id":id.to_string(), "state":p.state, "cycles":p.cohort.device.backend(),
                "path":path,"rtt_ms":rtt.map(|d|d.as_millis()),"rtt_us":rtt.map(|d|d.as_micros()),
                "reason":p.reason, "leased":p.leased,
                "cache_hit_bytes":p.hits, "input_bytes_sent":p.input
            }));
        }
        for id in s.trust.peers() {
            if !s.peers.contains_key(&id) {
                workers
                    .push(json!({"id":id.to_string(),"state":"offline","reason":"worker_offline"}));
            }
        }
        let jobs: Vec<_> = s
            .runs
            .values()
            .map(Run::summary)
            .chain(s.history.iter().cloned())
            .take(MAX_RUNS)
            .enumerate()
            .map(|(index, mut job)| {
                if index != 0
                    && let Some(row) = job.as_object_mut()
                {
                    row.remove("provenance");
                }
                job
            })
            .collect();
        json!({"role":"home","epoch":s.trust.epoch(),"workers":workers,"jobs":jobs,"reason":s.reason})
    }

    /// The supervisor rechecks the persisted logical ID even for an existing
    /// connection. A destroyed session name never reactivates its old grant.
    pub(crate) fn allowed(&self, s: &State, id: EndpointId, owner: Owner, run: &Run) -> bool {
        !run.cancel.is_cancelled()
            // A batch is fenced to the one connection chosen when it started.
            && run.bound.is_none_or(|bound| bound == owner)
            && s.peers.get(&id).is_some_and(|p| {
                p.owner == owner
                    && self.matches(p.cohort, run.spec.recipe.device)
                    && (self.exact(p.cohort, run.spec.recipe.device)
                        || run.spec.recipe.product.portable())
                    && p.conn.open()
            })
            && s.trust.allowed(id, run.generation)
            && (self.0.check)(&run.spec.session, run.generation)
    }

    pub fn ready(&self, generation: Id, device: Device) -> bool {
        self.can_offer(generation, device, true)
    }

    fn can_offer(&self, generation: Id, device: Device, sequence: bool) -> bool {
        let s = self.lock();
        !(self.0.upgrading)()
            && s.peers.iter().any(|(id, p)| {
                p.state == "idle"
                    && (sequence || self.exact(p.cohort, device))
                    && self.matches(p.cohort, device)
                    && s.trust.allowed(*id, generation)
                    && p.conn.open()
            })
    }

    /// The worker a [`Placement::Batch`] run would be bound to now, or the reason none can
    /// take it. Unlike [`Self::ready`], a granted, compatible worker that is still warming
    /// or finishing other work counts: the batch waits for it within its bounded wait.
    pub fn batch_worker(&self, generation: Id, device: Device) -> Result<EndpointId, &'static str> {
        let s = self.lock();
        let owner = self.choose(&s, generation, device, None)?;
        EndpointId::from_bytes(&owner.peer).map_err(|_| "worker_offline")
    }

    /// Why a batch that [`Self::start`] declined could not start now: its session closed,
    /// or [`Self::batch_worker`]'s current reason. The state can change between calls, so
    /// `worker_unavailable` covers a race in which a worker became usable again.
    pub fn batch_refusal(&self, session: &str, generation: Id, device: Device) -> &'static str {
        if !(self.0.check)(session, generation) {
            return "session_closed";
        }
        self.batch_worker(generation, device)
            .err()
            .unwrap_or("worker_unavailable")
    }

    /// Prefer an idle lane, then this machine's exact profile, then a worker that already
    /// staged `scene`. Ties follow the stable peer order. The error is the most specific
    /// reason seen: a busy or refusing match, an incompatible profile, a missing session
    /// grant, or no connected worker.
    fn choose(
        &self,
        s: &State,
        generation: Id,
        device: Device,
        scene: Option<Hash>,
    ) -> Result<Owner, &'static str> {
        if (self.0.upgrading)() {
            return Err("broker_upgrading");
        }
        let mut reason = (0, "worker_offline");
        let mut best: Option<((bool, bool, bool), Owner)> = None;
        for (id, p) in &s.peers {
            let mut note = |rank, why| {
                if rank > reason.0 {
                    reason = (rank, why);
                }
            };
            if !s.trust.allowed(*id, generation) {
                note(1, "session_not_granted");
                continue;
            }
            if !self.matches(p.cohort, device) {
                note(2, "no_compatible_worker");
                continue;
            }
            if !p.conn.open() {
                continue;
            }
            if !matches!(p.state, "idle" | "warming" | "rendering" | "calibrating") {
                note(3, p.reason.unwrap_or("worker_busy"));
                continue;
            }
            let rank = (
                p.state == "idle",
                self.exact(p.cohort, device),
                scene.is_some() && p.last_scene == scene,
            );
            if best.is_none_or(|(top, _)| rank > top) {
                best = Some((rank, p.owner));
            }
        }
        best.map(|(_, owner)| owner).ok_or(reason.1)
    }

    /// Why a batch can no longer finish, or None while its bound worker may still deliver.
    /// Every failure leaves the units uncommitted at home: nothing falls back to this lane.
    fn batch_failure(&self, s: &State, r: &Run, now: Instant) -> Option<Value> {
        let worker = r.bound.and_then(|o| EndpointId::from_bytes(&o.peer).ok());
        let fail = |detail: Value| {
            let mut detail = detail;
            detail["worker"] = worker.map(|id| id.to_string()).into();
            detail["verified"] = r.scheduler.verified().into();
            detail["total"] = r.spec.frames.len().into();
            Some(detail)
        };
        let reason = |why: &str| json!({ "reason": why });
        // Every frame is verified: a later loss cannot take them back.
        if r.scheduler.complete() {
            return None;
        }
        if !(self.0.check)(&r.spec.session, r.generation) {
            return fail(reason("session_closed"));
        }
        if r.scheduler.failed() {
            let mut detail = reason("attempt_limit");
            if let Some(after) = r.refusal.as_ref().and_then(|v| v["reason"].as_str()) {
                detail["after"] = after.into();
            }
            return fail(detail);
        }
        let (Some(bound), Some(id)) = (r.bound, worker) else {
            return fail(reason("worker_unavailable"));
        };
        if !s.trust.admitted(id) {
            return fail(reason("worker_revoked"));
        }
        if !s.trust.allowed(id, r.generation) {
            return fail(reason("session_not_granted"));
        }
        if r.declined.contains(&bound.peer) {
            return fail(
                r.refusal
                    .clone()
                    .unwrap_or_else(|| reason("worker_render_failed")),
            );
        }
        let Some(peer) = s
            .peers
            .get(&id)
            .filter(|p| p.owner == bound && p.conn.open())
        else {
            // The bound connection ended (a reconnect has a new epoch): a loss. Name a
            // rejected result if that is what ended it.
            return fail(
                r.refusal
                    .clone()
                    .filter(|v| v["reason"] == "invalid_result")
                    .unwrap_or_else(|| reason("worker_offline")),
            );
        };
        if r.scheduler.in_flight() == 0 && r.remote_expired(now) {
            let mut detail = reason("remote_timeout");
            detail["worker_state"] = peer.state.into();
            if let Some(why) = peer.reason {
                detail["worker_reason"] = why.into();
            }
            return fail(detail);
        }
        None
    }

    /// One poll of a batch: fail it, or re-arm its wait whenever the bound worker holds no
    /// lease (before its first lease, after a yield, between leases).
    fn batch_turn(&self, s: &mut State, id: Id, now: Instant) -> Result<()> {
        let r = s.runs.get_mut(&id).context("run closed")?;
        if r.cancel.is_cancelled() {
            return Ok(());
        }
        r.scheduler.expire(now);
        let r = s.runs.get(&id).context("run closed")?;
        if let Some(detail) = self.batch_failure(s, r, now) {
            let r = s.runs.get_mut(&id).context("run closed")?;
            r.refusal = Some(detail.clone());
            r.failed = true;
            return Err(Failure(detail).into());
        }
        let r = s.runs.get_mut(&id).context("run closed")?;
        if r.scheduler.in_flight() > 0 {
            r.remote_until = None;
        } else if r.remote_until.is_none() && !r.scheduler.complete() {
            r.remote_until = Some(now + remote_wait(r.bundle.manifest.len));
        }
        Ok(())
    }

    /// Space on the filesystem where the broker stages actor uploads.
    pub fn available_bytes(&self) -> std::io::Result<u64> {
        fs2::available_space(&self.0.dir)
    }

    /// None is the sole pre-dispatch fallback. Once a run exists, a failure
    /// cannot be hidden by retrying an entire public invocation locally.
    pub fn start_stream(
        &self,
        spec: RunSpec,
        generation: Id,
        size: u64,
        source: impl std::io::Read,
    ) -> Result<Option<RunHandle>> {
        anyhow::ensure!(
            (1..=crate::manifest::MAX_DATA).contains(&size),
            "invalid scene size: {size}"
        );
        std::fs::create_dir_all(&self.0.dir)?;
        let mut file = tempfile::tempfile_in(&self.0.dir)?;
        let copied = std::io::copy(&mut std::io::Read::take(source, size), &mut file)?;
        anyhow::ensure!(
            copied == size,
            "incomplete scene: expected {size} bytes, received {copied}"
        );
        // SAFETY: anonymous private file, never shared or modified after upload.
        let scene = unsafe { memmap2::Mmap::map(&file)? };
        self.start(spec, generation, scene)
    }

    pub fn start(
        &self,
        spec: RunSpec,
        generation: Id,
        scene: impl AsRef<[u8]> + Send + Sync + 'static,
    ) -> Result<Option<RunHandle>> {
        ensure!(
            spec.recipe.dimensions().is_some()
                && (1..=100_000).contains(&spec.frames.len())
                && spec
                    .frames
                    .iter()
                    .all(|frame| frame.unsigned_abs() <= 1_048_574)
                && (1..=MAX_SCENE).contains(&scene.as_ref().len())
                // A sample range is only ever a remote-first still's worker share.
                && match spec.placement {
                    Placement::Shared => {
                        !matches!(spec.recipe.product, crate::Product::Split { .. })
                    }
                    Placement::Remote => {
                        spec.frames.len() == 1 && spec.recipe.product.portable()
                    }
                    // Whole sequence frames only: never a tile or a sample range.
                    Placement::Batch => spec.recipe.product == crate::Product::Sequence,
                },
            "invalid run"
        );
        let batch = spec.placement.remote_only();
        let open = if batch {
            self.batch_worker(generation, spec.recipe.device).is_ok()
        } else {
            self.can_offer(
                generation,
                spec.recipe.device,
                spec.recipe.product.portable(),
            )
        };
        if !(self.0.check)(&spec.session, generation) || !open {
            return Ok(None);
        }
        let manifest = Manifest::from_bytes(scene.as_ref(), spec.recipe)?;
        let descriptor = manifest.encode()?;
        let digest = sha256(&descriptor);
        let id = random();
        let mut scheduler = Scheduler::new(&spec.frames, spec.chunk_size)?;
        if batch {
            scheduler = scheduler.without_home_reserve();
        }
        let journal = Journal::create(&self.0.dir, id, generation, digest, manifest.recipe_hash())?;
        let journal = Arc::new(RunJournal(Mutex::new(Some(journal))));
        let mut s = self.lock();
        if (self.0.upgrading)() {
            return Ok(None);
        }
        ensure!(
            s.runs.len() < MAX_RUNS && !s.runs.contains_key(&id),
            "farm saturated"
        );
        let now = self.now();
        // A shared run starts on home, which also renders every calibration
        // reference. A remote-first run leaves its unit for a worker's offer.
        // A batch binds the worker now, preferring one that already staged this scene.
        let (first, remote_until, bound) = match spec.placement {
            Placement::Remote => (None, Some(now + remote_wait(manifest.len)), None),
            Placement::Batch => {
                let Ok(owner) =
                    self.choose(&s, generation, spec.recipe.device, Some(manifest.sha256))
                else {
                    return Ok(None);
                };
                (None, Some(now + remote_wait(manifest.len)), Some(owner))
            }
            Placement::Shared => {
                let ready = s.peers.len() + 1;
                let first = scheduler.pull(LOCAL, ready, now).context("empty run")?;
                (Some(first), None, None)
            }
        };
        s.runs.insert(
            id,
            Run {
                id,
                generation,
                spec,
                scheduler,
                journal,
                receipts: VecDeque::new(),
                bundle: Arc::new(Bundle {
                    scene: Arc::new(scene),
                    manifest,
                    descriptor,
                    digest,
                }),
                cancel: CancellationToken::new(),
                declined: BTreeSet::new(),
                refusal: None,
                last_committed: None,
                input: 0,
                hits: 0,
                output: 0,
                contributors: BTreeMap::new(),
                relay: Default::default(),
                local_count: 0,
                probes: Default::default(),
                mixed: None,
                trace: Default::default(),
                started: now,
                local_frame: None,
                remote_until,
                remote: None,
                bound,
                failed: false,
            },
        );
        s.order.push_back(id);
        s.reason = None;
        self.0.changed.notify_waiters();
        Ok(Some(RunHandle {
            home: self.clone(),
            id,
            local: first.map(queue).unwrap_or_default(),
            delivered: 0,
        }))
    }

    /// Home's reason to render a remote-first unit itself, or None while a
    /// worker can still take it. Even then, home only gets the unit if no
    /// worker holds it: the scheduler issues each pending unit once.
    fn remote_fallback(&self, s: &State, r: &Run, now: Instant) -> Option<&'static str> {
        if r.scheduler.attempted() {
            return Some("worker_failed");
        }
        if r.remote_expired(now) {
            return Some("remote_timeout");
        }
        let candidate = s.peers.iter().any(|(id, p)| {
            matches!(p.state, "idle" | "warming" | "rendering" | "calibrating")
                && !r.declined.contains(&p.owner.peer)
                && self.allowed(s, *id, p.owner, r)
        });
        (!candidate).then_some("worker_unavailable")
    }

    pub(crate) fn disconnect(&self, id: EndpointId, owner: Owner) {
        let mut s = self.lock();
        if s.peers.get(&id).is_some_and(|p| p.owner == owner) {
            s.peers.remove(&id);
            for run in s.runs.values_mut() {
                // Another worker's loss is not a batch's: it can neither have held a
                // unit of the batch nor explain why the batch's own worker stopped.
                if run.bound.is_some_and(|bound| bound != owner) {
                    continue;
                }
                if !run.scheduler.complete() && !run.declined.contains(&owner.peer) {
                    run.refusal.get_or_insert_with(
                        || json!({"reason":"worker_offline","worker":id.to_string()}),
                    );
                }
                run.release(owner);
            }
        }
        self.0.changed.notify_waiters();
    }

    /// The CPU decoder and disk sync run outside the QUIC reader. Recheck
    /// authority *after* decoding under the same lock used for revoke/cancel.
    pub(crate) async fn commit(
        &self,
        run: Id,
        owner: Owner,
        attempt: Id,
        unit: Unit,
        bytes: Vec<u8>,
        elapsed_ms: u64,
    ) -> Result<Hash> {
        if !(1..=MAX_IMAGE).contains(&bytes.len()) {
            return Err(Invalid("invalid image length").into());
        }
        let this = self.clone();
        let stopped = CancellationToken::new();
        let _cancel = stopped.clone().drop_guard();
        let mut work = tokio::task::spawn_blocking(move || {
            let received = this.now();
            let (dimensions, journal, probe) = {
                let s = this.lock();
                let r = s.runs.get(&run).context("run closed")?;
                ensure!(
                    r.authority(owner)
                        .current(owner, attempt, unit.ordinal, received)
                        && unit == r.unit(unit.ordinal),
                    "stale result"
                );
                let probe = r
                    .probes
                    .get(&owner)
                    .filter(|_| r.probing(owner))
                    .map(|p| p.slot);
                (
                    r.spec
                        .recipe
                        .dimensions()
                        .context("invalid image dimensions")?,
                    r.journal.clone(),
                    probe,
                )
            };
            let reference = probe.map(|_| journal.access(|j| j.read(0))).transpose()?;
            let digest = sha256(&bytes);
            // The peer's bytes, not the connection, are at fault.
            let image =
                (this.0.decode)(&bytes, dimensions).map_err(|_| Invalid("undecodable image"))?;
            let stored = sha256(&image);
            let metrics = reference
                .map(|reference| png::compare(&reference, &image, dimensions))
                .transpose()?;
            let receipt = Receipt {
                peer: owner.peer,
                epoch: owner.epoch,
                attempt,
                ordinal: probe.unwrap_or(unit.ordinal),
                frame: unit.frame,
                sha256: stored,
            };
            let accept = || {
                let mut s = this.lock();
                let r = s.runs.get(&run).context("run closed")?;
                let (device, mixed, worker) = if owner != LOCAL {
                    let id = EndpointId::from_bytes(&owner.peer)?;
                    ensure!(this.allowed(&s, id, owner, r), "grant closed");
                    let peer = s.peers[&id].cohort;
                    (
                        peer.device,
                        !this.exact(peer, r.spec.recipe.device),
                        Some(id),
                    )
                } else {
                    (r.spec.recipe.device, false, None)
                };
                let r = s.runs.get_mut(&run).context("run closed")?;
                let now = this.now();
                ensure!(
                    !stopped.is_cancelled()
                        && !r.cancel.is_cancelled()
                        && (this.0.check)(&r.spec.session, r.generation)
                        && r.authority(owner)
                            .current(owner, attempt, unit.ordinal, now),
                    "stale receipt"
                );
                let committed = r.authority_mut(owner).commit(
                    owner,
                    attempt,
                    unit.ordinal,
                    digest,
                    elapsed_ms,
                    now,
                )?;
                if let Some(metrics) = metrics {
                    let probe = r.probes.get_mut(&owner).context("unknown calibration")?;
                    probe.metrics = Some(metrics);
                    if !metrics.passes(r.spec.calibration) {
                        r.declined.insert(owner.peer);
                        r.refusal = Some(
                            json!({"reason":"calibration_failed","worker":hex::encode(owner.peer),
                        "mae_milli":metrics.mae_milli,"max":metrics.max,
                        "p99_99":metrics.p99_99,"outliers_gt32":metrics.outliers_gt32}),
                        );
                    }
                } else if committed {
                    r.last_committed = Some(unit.frame);
                    // A later same-backend contributor must not mask an earlier
                    // cross-backend contribution in the public device report.
                    if mixed && (r.mixed.is_none() || device != r.spec.recipe.device) {
                        r.mixed = Some(device);
                    }
                    let end_ms = received.duration_since(r.started).as_millis() as u64;
                    r.trace
                        .push_back(json!({"frame":unit.frame,"cycles":device.backend(),
                    "sha256":hex::encode(stored),"elapsed_ms":elapsed_ms,
                    "received_ms":end_ms}));
                    if r.trace.len() > 48 {
                        r.trace.pop_front();
                    }
                    r.receipts.push_back((unit.ordinal, elapsed_ms));
                    if owner == LOCAL {
                        r.local_frame = None;
                        r.local_count += 1;
                    } else {
                        *r.contributors.entry(owner.peer).or_default() += 1;
                    }
                    if let Some(worker) = worker
                        && r.remote_first()
                    {
                        r.remote = Some(RemoteReceipt {
                            device,
                            worker: worker.to_string(),
                            exact: !mixed,
                        });
                    }
                }
                this.0.changed.notify_waiters();
                Ok(digest)
            };
            journal.access(|j| j.commit_checked(receipt, &image, accept))
        });
        // The verifier and journal run on the blocking pool. Neither a
        // second lane nor a slow disk should consume this attempt's TTL.
        let mut beat = tokio::time::interval(crate::link::BEAT);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
        loop {
            tokio::select! {
                biased;
                result=&mut work=>return result?,
                _=tokio::time::sleep_until(deadline)=>bail!("verification timeout"),
                _=beat.tick()=>{
                    if let Some(r)=self.lock().runs.get_mut(&run) {
                        // False includes a successful commit racing its task
                        // notification. Only the fenced writer decides acceptance.
                        r.authority_mut(owner).renew(owner,attempt,self.now());
                    }
                }
            }
        }
    }
}

fn queue(lease: Lease) -> VecDeque<(Id, Unit)> {
    lease
        .units
        .into_iter()
        .map(|u| (lease.attempt, u))
        .collect()
}

pub enum Event {
    Render {
        attempt: Id,
        unit: Unit,
    },
    Verified {
        unit: Unit,
        png: Vec<u8>,
        elapsed_ms: u64,
        done: u32,
    },
    Complete,
}

/// RAII run authority, owned only by the originating process's local channel.
pub struct RunHandle {
    home: Home,
    id: Id,
    local: VecDeque<(Id, Unit)>,
    delivered: u32,
}

impl RunHandle {
    /// Measured by the local actor around its native call. Advisory only:
    /// wall-clock adjustments must never influence a lease or a commit.
    pub fn local_interval(&self, unit: Unit, started: u64, ended: u64) {
        if let Some(r) = self.home.lock().runs.get_mut(&self.id)
            && let Some(row) = r.trace.iter_mut().rev().find(|row| {
                row["frame"] == unit.frame
                    && row["cycles"] == r.spec.recipe.device.backend()
                    && row["started_us"].is_null()
            })
        {
            row["started_us"] = started.into();
            row["ended_us"] = ended.into();
        }
    }

    /// A completed broker run with no remote contributor is still valid.
    /// Explain why it stayed local, without authorizing a second render.
    pub fn home_only(&self) -> Option<Value> {
        let state = self.home.lock();
        let run = state.runs.get(&self.id)?;
        run.contributors.is_empty().then(|| {
            run.refusal
                .clone()
                .unwrap_or_else(|| json!({"reason":"home_finished_before_delegation"}))
        })
    }

    pub fn mixed(&self) -> Option<Device> {
        self.home.lock().runs.get(&self.id).and_then(|r| r.mixed)
    }

    /// The worker that committed a remote-first unit; None for a shared run
    /// or a unit home rendered.
    pub fn remote(&self) -> Option<RemoteReceipt> {
        self.home
            .lock()
            .runs
            .get(&self.id)
            .and_then(|r| r.remote.clone())
    }
    pub fn id(&self) -> Id {
        self.id
    }

    pub fn cancel(&self) {
        self.home.cancel(self.id);
    }

    pub fn renew(&self, attempt: Id) -> bool {
        self.home
            .lock()
            .runs
            .get_mut(&self.id)
            .is_some_and(|r| r.scheduler.renew(LOCAL, attempt, self.home.now()))
    }

    pub async fn rendered(
        &self,
        attempt: Id,
        unit: Unit,
        png: Vec<u8>,
        elapsed_ms: u64,
    ) -> Result<()> {
        self.home
            .commit(self.id, LOCAL, attempt, unit, png, elapsed_ms)
            .await?;
        Ok(())
    }

    pub async fn next(&mut self) -> Result<Event> {
        loop {
            let changed = self.home.0.changed.notified();
            let receipt = {
                let mut s = self.home.lock();
                let ready = s.peers.len() + 1;
                let now = self.home.now();
                let r = s.runs.get(&self.id).context("run closed")?;
                // None: a worker may still take this remote-first unit. A batch
                // never has a home turn; it either progresses or fails here.
                let turn = if r.remote_only() {
                    self.home.batch_turn(&mut s, self.id, now)?;
                    None
                } else {
                    match r.remote_until {
                        None => Some(None),
                        Some(_) => self.home.remote_fallback(&s, r, now).map(Some),
                    }
                };
                let r = s.runs.get_mut(&self.id).context("run closed")?;
                ensure!(!r.cancel.is_cancelled(), "cancelled");
                ensure!(
                    (self.home.0.check)(&r.spec.session, r.generation),
                    "generation closed"
                );
                r.scheduler.expire(now);
                if let Some((n, elapsed_ms)) = r.receipts.pop_front() {
                    Some((r.journal.clone(), r.unit(n), elapsed_ms))
                } else {
                    if r.scheduler.complete() {
                        return Ok(Event::Complete);
                    }
                    if r.scheduler.failed() {
                        bail!("attempt limit exceeded");
                    }
                    if self.local.is_empty()
                        && let Some(fallback) = turn
                        && let Some(lease) = r.scheduler.pull(LOCAL, ready, now)
                    {
                        if let Some(reason) = fallback {
                            r.refusal.get_or_insert_with(|| json!({ "reason": reason }));
                        }
                        self.local = queue(lease);
                    }
                    if let Some((attempt, unit)) = self.local.pop_front() {
                        ensure!(
                            r.scheduler.current(LOCAL, attempt, unit.ordinal, now),
                            "expired local attempt"
                        );
                        r.local_frame = Some(unit.frame);
                        return Ok(Event::Render { attempt, unit });
                    }
                    None
                }
            };
            if let Some((journal, unit, elapsed_ms)) = receipt {
                // Delivery is synchronous once the receipt is queued. The
                // daemon drives this on a dedicated session thread; yield
                // the executor slot if called from a pool thread instead.
                let read = || journal.access(|j| j.read(unit.ordinal));
                let png = if matches!(
                    tokio::runtime::Handle::current().runtime_flavor(),
                    tokio::runtime::RuntimeFlavor::MultiThread
                ) {
                    tokio::task::block_in_place(read)?
                } else {
                    read()?
                };
                // A cancellation or generation change may have won while
                // the journal was being read without the broker lock.
                let state = self.home.lock();
                let active = state.runs.get(&self.id).context("run closed")?;
                ensure!(!active.cancel.is_cancelled(), "cancelled");
                ensure!(
                    (self.home.0.check)(&active.spec.session, active.generation),
                    "generation closed"
                );
                self.delivered += 1;
                return Ok(Event::Verified {
                    unit,
                    png,
                    elapsed_ms,
                    done: self.delivered,
                });
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), changed).await;
        }
    }
}

impl Home {
    pub fn cancel(&self, id: Id) {
        if let Some(r) = self.lock().runs.get_mut(&id) {
            r.cancel.cancel();
            r.scheduler.cancel();
            for probe in r.probes.values_mut() {
                probe.scheduler.cancel();
            }
        }
        self.0.changed.notify_waiters();
    }
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        let mut s = self.home.lock();
        if let Some(r) = s.runs.remove(&self.id) {
            s.order.retain(|id| id != &self.id);
            if !r.scheduler.complete() {
                r.cancel.cancel();
            }
            s.history.push_front(r.summary());
            s.history.truncate(HISTORY);
            drop(s);
            self.home.0.changed.notify_waiters();
            drop(r);
        }
    }
}

/// Remote-first placement on the deterministic transport boundary: the
/// broker's own clock, leases and receipts, with no sockets or sleeps.
#[cfg(all(test, feature = "test-hooks"))]
mod remote_first {
    use super::*;
    use crate::{
        Product, Recipe,
        home::testing::{Driver, Participant},
        iroh::{EndpointAddr, SecretKey, TransportAddr},
        trust::Role,
    };
    use std::{
        net::{Ipv4Addr, SocketAddr},
        pin::pin,
        task::{Context as TaskContext, Poll, Waker},
    };

    const GENERATION: Id = [7; 16];
    const CPU: Cohort = Cohort {
        abi: [4; 32],
        profile: [5; 32],
        device: Device::Cpu,
    };

    fn spec(placement: Placement, frames: Vec<i32>, device: Device) -> RunSpec {
        RunSpec {
            calibration: Default::default(),
            session: "shot".into(),
            job: None,
            recipe: Recipe {
                product: Product::Sequence,
                device,
                width: 8,
                height: 8,
                percentage: 100,
                samples: 1,
            },
            frames,
            chunk_size: 1,
            placement,
        }
    }

    fn scene() -> Vec<u8> {
        [b"BLENDER".as_slice(), &[3; 64]].concat()
    }

    fn png(tint: u8) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = ::png::Encoder::new(&mut bytes, 8, 8);
        encoder.set_color(::png::ColorType::Rgba);
        encoder.set_depth(::png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[tint, 9, 27, 255].repeat(64))
            .unwrap();
        bytes
    }

    struct Rig {
        driver: Driver,
        lane: Participant,
        _root: tempfile::TempDir,
    }

    fn rig(home: Cohort, worker: Cohort, mixed: bool) -> Rig {
        let root = tempfile::tempdir().unwrap();
        let trust = Trust::fixture(&root.path().join("home"), Role::Home, [10; 32]).unwrap();
        let mut driver = Driver::new(trust, root.path().join("receipts"), home).unwrap();
        Arc::get_mut(&mut driver.home.0).unwrap().mixed_gpu = mixed;
        let mut lane = Participant::new(SecretKey::from_bytes(&[101; 32]).public(), worker);
        let addr = EndpointAddr::from_parts(
            driver.home.id(),
            [TransportAddr::Ip(SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                4433,
            )))],
        );
        let ticket = driver
            .home
            .host(lane.id, GENERATION, addr)
            .unwrap()
            .unwrap()
            .encode();
        assert!(driver.connect(&mut lane, Some(&ticket)).unwrap());
        Rig {
            driver,
            lane,
            _root: root,
        }
    }

    /// One poll of the local lane: None while it must wait.
    fn poll(run: &mut RunHandle) -> Option<Event> {
        let mut next = pin!(run.next());
        match next
            .as_mut()
            .poll(&mut TaskContext::from_waker(Waker::noop()))
        {
            Poll::Ready(event) => Some(event.unwrap()),
            Poll::Pending => None,
        }
    }

    fn wait() -> Duration {
        remote_wait(scene().len() as u64)
    }

    /// Drive a run whose only unit is already committed to its end.
    fn delivered(run: &mut RunHandle) -> Unit {
        let Some(Event::Verified { unit, done: 1, .. }) = poll(run) else {
            panic!("expected the verified unit");
        };
        assert!(matches!(poll(run), Some(Event::Complete)));
        unit
    }

    async fn render_home(run: &mut RunHandle) {
        let Some(Event::Render { attempt, unit }) = poll(run) else {
            panic!("home should render the unit");
        };
        run.rendered(attempt, unit, png(1), 5).await.unwrap();
        assert_eq!(delivered(run).frame, 42);
    }

    #[test]
    fn remote_placement_is_one_sequence_unit() {
        let rig = rig(CPU, CPU, false);
        for frames in [vec![1, 2], vec![]] {
            let spec = spec(Placement::Remote, frames, Device::Cpu);
            assert!(rig.driver.home.start(spec, GENERATION, scene()).is_err());
        }
        let mut tile = spec(Placement::Remote, vec![1], Device::Cpu);
        tile.recipe.product = Product::Tile;
        assert!(rig.driver.home.start(tile, GENERATION, scene()).is_err());
    }

    #[tokio::test]
    async fn shared_runs_still_start_on_home() {
        let rig = rig(CPU, CPU, false);
        let spec = spec(Placement::Shared, vec![42], Device::Cpu);
        let mut run = rig
            .driver
            .home
            .start(spec, GENERATION, scene())
            .unwrap()
            .unwrap();
        // The unit is already leased to home: a worker's offer has nothing.
        assert!(rig.driver.offer(rig.lane).unwrap().is_none());
        render_home(&mut run).await;
        assert!(run.remote().is_none());
    }

    #[tokio::test]
    async fn a_worker_wins_and_home_never_duplicates_it() {
        let rig = rig(CPU, CPU, false);
        let spec = spec(Placement::Remote, vec![42], Device::Cpu);
        let mut run = rig
            .driver
            .home
            .start(spec, GENERATION, scene())
            .unwrap()
            .unwrap();
        assert!(
            poll(&mut run).is_none(),
            "home waits for the worker's offer"
        );
        let envelope = rig.driver.offer(rig.lane).unwrap().expect("first offer");
        rig.driver.fetch(&envelope).unwrap();
        let lease = rig.driver.take(&envelope).unwrap().expect("unit lease");
        assert_eq!(lease.units.len(), 1);
        // Past the bounded wait, a live worker lease still owns the unit.
        let mut waited = Duration::ZERO;
        while waited <= wait() {
            rig.driver.advance(Duration::from_secs(10));
            waited += Duration::from_secs(10);
            rig.driver.heartbeat(&envelope, lease.attempt).unwrap();
            assert!(poll(&mut run).is_none(), "home duplicated a leased unit");
        }
        rig.driver
            .deliver(&envelope, lease.attempt, lease.units[0], png(2))
            .await
            .unwrap();
        assert_eq!(delivered(&mut run).frame, 42);
        assert_eq!(
            run.remote(),
            Some(RemoteReceipt {
                device: Device::Cpu,
                worker: rig.lane.id.to_string(),
                exact: true,
            })
        );
        assert!(run.home_only().is_none());
        assert_eq!(rig.driver.home.lock().runs[&run.id()].local_count, 0);
    }

    #[tokio::test]
    async fn home_renders_after_the_bounded_wait() {
        let rig = rig(CPU, CPU, false);
        let spec = spec(Placement::Remote, vec![42], Device::Cpu);
        let mut run = rig
            .driver
            .home
            .start(spec, GENERATION, scene())
            .unwrap()
            .unwrap();
        rig.driver.advance(wait() - Duration::from_secs(1));
        assert!(poll(&mut run).is_none());
        rig.driver.advance(Duration::from_secs(1));
        render_home(&mut run).await;
        // The worker's late offer finds nothing to render.
        assert!(rig.driver.offer(rig.lane).unwrap().is_none());
        assert!(run.remote().is_none());
        assert_eq!(run.home_only().unwrap()["reason"], "remote_timeout");
    }

    #[tokio::test]
    async fn a_yielding_worker_hands_the_unit_straight_home() {
        let rig = rig(CPU, CPU, false);
        let spec = spec(Placement::Remote, vec![42], Device::Cpu);
        let mut run = rig
            .driver
            .home
            .start(spec, GENERATION, scene())
            .unwrap()
            .unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        let lease = rig.driver.take(&envelope).unwrap().unwrap();
        rig.driver.yield_to_local(&envelope);
        render_home(&mut run).await;
        assert!(
            rig.driver
                .deliver(&envelope, lease.attempt, lease.units[0], png(2))
                .await
                .is_err(),
            "the yielded attempt cannot commit a second winner"
        );
        assert_eq!(run.home_only().unwrap()["reason"], "local_priority");
    }

    #[tokio::test]
    async fn a_large_scene_waits_its_whole_staging_budget() {
        let rig = rig(CPU, CPU, false);
        let large = [b"BLENDER".as_slice(), &vec![5; 3 << 20]].concat();
        let wait = remote_wait(large.len() as u64);
        assert_eq!(
            wait,
            Duration::from_secs(124),
            "120 s grace plus 1 s per started MiB"
        );
        assert!(wait > self::wait());
        let spec = spec(Placement::Remote, vec![42], Device::Cpu);
        let mut run = rig
            .driver
            .home
            .start(spec, GENERATION, large)
            .unwrap()
            .unwrap();
        rig.driver.advance(wait - Duration::from_secs(1));
        assert!(
            poll(&mut run).is_none(),
            "home cut a large scene's transfer short"
        );
        rig.driver.advance(Duration::from_secs(1));
        render_home(&mut run).await;
        assert_eq!(run.home_only().unwrap()["reason"], "remote_timeout");
    }

    #[tokio::test]
    async fn a_worker_cannot_lease_the_unit_after_the_wait() {
        let rig = rig(CPU, CPU, false);
        let spec = spec(Placement::Remote, vec![42], Device::Cpu);
        let mut run = rig
            .driver
            .home
            .start(spec, GENERATION, scene())
            .unwrap()
            .unwrap();
        // Staged in time, but the lease request arrives after the wait.
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        rig.driver.advance(wait());
        assert!(rig.driver.take(&envelope).unwrap().is_none());
        // Nor is it offered again while home has not taken it yet.
        assert!(rig.driver.offer(rig.lane).unwrap().is_none());
        render_home(&mut run).await;
        assert_eq!(run.home_only().unwrap()["reason"], "remote_timeout");
        assert_eq!(rig.driver.home.lock().runs[&run.id()].local_count, 1);
    }

    #[tokio::test]
    async fn a_calibrating_worker_still_counts_as_taking_the_unit() {
        let rig = rig(CPU, CPU, false);
        let spec = spec(Placement::Remote, vec![42], Device::Cpu);
        let mut run = rig
            .driver
            .home
            .start(spec, GENERATION, scene())
            .unwrap()
            .unwrap();
        for state in ["calibrating", "rendering", "warming"] {
            rig.driver
                .home
                .lock()
                .peers
                .get_mut(&rig.lane.id)
                .unwrap()
                .state = state;
            assert!(poll(&mut run).is_none(), "{state} worker was skipped");
        }
        rig.driver
            .home
            .lock()
            .peers
            .get_mut(&rig.lane.id)
            .unwrap()
            .state = "yielded";
        render_home(&mut run).await;
        assert_eq!(run.home_only().unwrap()["reason"], "worker_unavailable");
    }

    #[test]
    fn status_reports_remote_stills_uncalibrated_and_keeps_local_reasons() {
        let rig = rig(CPU, CPU, false);
        let shared = rig
            .driver
            .home
            .start(
                spec(Placement::Shared, vec![1], Device::Cpu),
                GENERATION,
                scene(),
            )
            .unwrap()
            .unwrap();
        let remote = rig
            .driver
            .home
            .start(
                spec(Placement::Remote, vec![2], Device::Cpu),
                GENERATION,
                scene(),
            )
            .unwrap()
            .unwrap();
        let status = rig.driver.home.snapshot();
        for job in status["jobs"].as_array().unwrap() {
            let expected = if job["placement"] == "remote" {
                "off"
            } else {
                "default"
            };
            assert_eq!(job["farm_calibration"], expected, "{job}");
        }
        drop((shared, remote));
        for reason in ["edit_buffers", "overrides", "auto_camera", "not_cycles"] {
            rig.driver.home.local_only(reason);
            assert_eq!(rig.driver.home.snapshot()["reason"], reason);
        }
    }

    #[tokio::test]
    async fn cancelling_a_remote_still_fences_both_lanes() {
        let rig = rig(CPU, CPU, false);
        // Cancelled while home waits for an offer: nothing renders anywhere.
        let spec = spec(Placement::Remote, vec![42], Device::Cpu);
        let mut waiting = rig
            .driver
            .home
            .start(spec.clone(), GENERATION, scene())
            .unwrap()
            .unwrap();
        assert!(poll(&mut waiting).is_none());
        waiting.cancel();
        assert!(waiting.next().await.is_err());
        assert!(rig.driver.offer(rig.lane).unwrap().is_none());
        drop(waiting);
        // Cancelled while the worker holds the lease: its result cannot commit, and home
        // never takes the unit over.
        let mut leased = rig
            .driver
            .home
            .start(spec, GENERATION, scene())
            .unwrap()
            .unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        let lease = rig.driver.take(&envelope).unwrap().unwrap();
        leased.cancel();
        assert!(leased.next().await.is_err());
        assert!(
            rig.driver
                .deliver(&envelope, lease.attempt, lease.units[0], png(2))
                .await
                .is_err()
        );
        assert!(leased.remote().is_none());
        let s = rig.driver.home.lock();
        assert_eq!(s.runs[&leased.id()].local_count, 0);
        assert_eq!(s.runs[&leased.id()].scheduler.verified(), 0);
    }

    #[tokio::test]
    async fn a_lost_worker_hands_the_unit_straight_home() {
        let rig = rig(CPU, CPU, false);
        let spec = spec(Placement::Remote, vec![42], Device::Cpu);
        let mut run = rig
            .driver
            .home
            .start(spec, GENERATION, scene())
            .unwrap()
            .unwrap();
        assert!(poll(&mut run).is_none());
        rig.driver.disconnect(rig.lane);
        render_home(&mut run).await;
        assert_eq!(run.home_only().unwrap()["reason"], "worker_offline");
    }

    #[tokio::test]
    async fn an_expired_worker_lease_hands_the_unit_home() {
        let rig = rig(CPU, CPU, false);
        let spec = spec(Placement::Remote, vec![42], Device::Cpu);
        let mut run = rig
            .driver
            .home
            .start(spec, GENERATION, scene())
            .unwrap()
            .unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        let lease = rig.driver.take(&envelope).unwrap().unwrap();
        rig.driver.advance(crate::leases::LEASE_TTL);
        render_home(&mut run).await;
        assert!(
            rig.driver
                .deliver(&envelope, lease.attempt, lease.units[0], png(2))
                .await
                .is_err()
        );
        assert_eq!(run.home_only().unwrap()["reason"], "worker_failed");
    }

    #[tokio::test]
    async fn a_mixed_profile_is_admitted_only_by_policy_and_never_calibrated() {
        let metal = Cohort {
            device: Device::Metal,
            ..CPU
        };
        let optix = Cohort {
            device: Device::Optix,
            profile: [6; 32],
            ..CPU
        };
        // Without the home's mixed policy the profile never becomes a lane.
        let root = tempfile::tempdir().unwrap();
        let trust = Trust::fixture(&root.path().join("home"), Role::Home, [10; 32]).unwrap();
        let mut strict = Driver::new(trust, root.path().join("receipts"), metal).unwrap();
        let mut lane = Participant::new(SecretKey::from_bytes(&[101; 32]).public(), optix);
        let addr = EndpointAddr::from_parts(
            strict.home.id(),
            [TransportAddr::Ip(SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                4433,
            )))],
        );
        let ticket = strict
            .home
            .host(lane.id, GENERATION, addr)
            .unwrap()
            .unwrap();
        assert!(!strict.connect(&mut lane, Some(&ticket.encode())).unwrap());
        let refused = spec(Placement::Remote, vec![42], Device::Metal);
        assert!(
            strict
                .home
                .start(refused, GENERATION, scene())
                .unwrap()
                .is_none()
        );

        let rig = rig(metal, optix, true);
        let spec = spec(Placement::Remote, vec![42], Device::Metal);
        let mut run = rig
            .driver
            .home
            .start(spec, GENERATION, scene())
            .unwrap()
            .unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        // No home reference frame: the lease is the real unit, not a probe.
        let lease = rig.driver.take(&envelope).unwrap().unwrap();
        assert_eq!(lease.units[0].ordinal, 0);
        rig.driver
            .deliver(&envelope, lease.attempt, lease.units[0], png(2))
            .await
            .unwrap();
        delivered(&mut run);
        let receipt = run.remote().unwrap();
        assert_eq!(receipt.device, Device::Optix);
        assert!(!receipt.exact);
        assert_eq!(run.mixed(), Some(Device::Optix));
        let status = rig.driver.home.snapshot();
        assert_eq!(status["jobs"][0]["placement"], "remote");
        assert_eq!(status["jobs"][0]["calibration"], serde_json::json!([]));
    }

    /// A split still's worker share: only remote-first, admitted across backends by the mixed
    /// policy like a sequence frame, and committed only as a carrier of the exact planes.
    #[tokio::test]
    async fn a_sample_range_is_a_remote_first_unit_checked_as_its_carrier() {
        let metal = Cohort {
            device: Device::Metal,
            ..CPU
        };
        let optix = Cohort {
            device: Device::Optix,
            profile: [6; 32],
            ..CPU
        };
        let split = |placement| {
            let mut spec = spec(placement, vec![42], Device::Metal);
            spec.recipe.product = Product::Split {
                offset: 1,
                total: 3,
            };
            spec.recipe.samples = 2;
            spec
        };
        let rig = rig(metal, optix, true);
        assert!(
            rig.driver
                .home
                .start(split(Placement::Shared), GENERATION, scene())
                .is_err()
        );
        let mut run = rig
            .driver
            .home
            .start(split(Placement::Remote), GENERATION, scene())
            .unwrap()
            .unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        let lease = rig.driver.take(&envelope).unwrap().unwrap();
        // A picture-sized image is not a carrier: the receipt is refused.
        assert!(
            rig.driver
                .deliver(&envelope, lease.attempt, lease.units[0], png(2))
                .await
                .is_err()
        );
        let rows = 8 * ba_protocol::farm::SPLIT_PLANES;
        let mut carrier = Vec::new();
        let mut encoder = ::png::Encoder::new(&mut carrier, 8, rows);
        encoder.set_color(::png::ColorType::Rgba);
        encoder.set_depth(::png::BitDepth::Eight);
        let pixels: Vec<u8> = (0..8 * rows * 4).map(|i| (i * 7) as u8).collect();
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&pixels).unwrap();
        writer.finish().unwrap();
        assert!(poll(&mut run).is_none(), "nothing was committed");
        rig.driver
            .deliver(&envelope, lease.attempt, lease.units[0], carrier)
            .await
            .unwrap();
        let Some(Event::Verified { png, .. }) = poll(&mut run) else {
            panic!("expected the verified carrier");
        };
        // Canonical re-encoding preserves every carrier byte.
        let mut reader = ::png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .unwrap();
        let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut decoded).unwrap();
        assert_eq!(decoded, pixels);
        assert!(matches!(poll(&mut run), Some(Event::Complete)));
        assert_eq!(run.remote().unwrap().device, Device::Optix);
    }

    // ----------------------------------------------------------------------- //
    // Placement::Batch: one bound worker, never home
    // ----------------------------------------------------------------------- //

    use crate::{home::testing::Envelope, wire::Reason};

    fn batch(frames: std::ops::Range<i32>, chunk_size: u32) -> RunSpec {
        RunSpec {
            chunk_size,
            calibration: Calibration::Off,
            ..spec(Placement::Batch, frames.collect(), Device::Cpu)
        }
    }

    /// One poll that may fail: None while the batch must wait.
    fn step(run: &mut RunHandle) -> Option<Result<Event>> {
        let mut next = pin!(run.next());
        match next
            .as_mut()
            .poll(&mut TaskContext::from_waker(Waker::noop()))
        {
            Poll::Ready(event) => Some(event),
            Poll::Pending => None,
        }
    }

    /// The batch's failure detail; it must never have handed home a unit.
    fn failure(run: &mut RunHandle) -> Value {
        match step(run) {
            Some(Err(error)) => error
                .downcast_ref::<Failure>()
                .unwrap_or_else(|| panic!("not a batch failure: {error:#}"))
                .0
                .clone(),
            Some(Ok(Event::Render { .. })) => panic!("home was asked to render a batch unit"),
            other => panic!("expected a failure, got {:?}", other.map(|e| e.is_ok())),
        }
    }

    /// Lease, deliver and drain every unit the bound worker can take on one offer.
    async fn render_offer(rig: &Rig, run: &mut RunHandle, envelope: &Envelope) -> Vec<usize> {
        let mut sizes = Vec::new();
        while let Some(lease) = rig.driver.take(envelope).unwrap() {
            let ordinals: Vec<u32> = lease.ordinals().collect();
            assert!(ordinals.windows(2).all(|w| w[1] == w[0] + 1));
            assert!((1..=64).contains(&lease.units.len()));
            sizes.push(lease.units.len());
            for unit in &lease.units {
                rig.driver
                    .deliver(envelope, lease.attempt, *unit, png(unit.ordinal as u8))
                    .await
                    .unwrap();
                let Some(Ok(Event::Verified { unit: got, .. })) = step(run) else {
                    panic!("expected the verified unit");
                };
                assert_eq!(got, *unit);
            }
        }
        sizes
    }

    fn second(rig: &mut Rig, key: u8, cohort: Cohort) -> Participant {
        let mut lane = Participant::new(SecretKey::from_bytes(&[key; 32]).public(), cohort);
        let addr = EndpointAddr::from_parts(
            rig.driver.home.id(),
            [TransportAddr::Ip(SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                4433,
            )))],
        );
        let ticket = rig
            .driver
            .home
            .host(lane.id, GENERATION, addr)
            .unwrap()
            .unwrap()
            .encode();
        assert!(rig.driver.connect(&mut lane, Some(&ticket)).unwrap());
        lane
    }

    #[tokio::test]
    async fn a_batch_runs_every_frame_on_one_bound_worker_and_never_home() {
        let mut rig = rig(CPU, CPU, false);
        let mut run = rig
            .driver
            .home
            .start(batch(0..150, 64), GENERATION, scene())
            .unwrap()
            .unwrap();
        // The worker chosen at start is the only lane: a second paired worker gets nothing.
        let other = second(&mut rig, 102, CPU);
        assert!(rig.driver.offer(other).unwrap().is_none());
        assert!(step(&mut run).is_none(), "home must wait, never render");
        let envelope = rig
            .driver
            .offer(rig.lane)
            .unwrap()
            .expect("bound worker offer");
        rig.driver.fetch(&envelope).unwrap();
        let sizes = render_offer(&rig, &mut run, &envelope).await;
        // More than 64 frames: several leases, all on the one prepared offer.
        assert!(sizes.len() > 2, "{sizes:?}");
        assert_eq!(sizes.iter().sum::<usize>(), 150);
        assert!(matches!(step(&mut run), Some(Ok(Event::Complete))));
        let receipt = run.remote().expect("worker receipt");
        assert_eq!(receipt.worker, rig.lane.id.to_string());
        assert!(receipt.exact);
        let s = rig.driver.home.lock();
        let r = &s.runs[&run.id()];
        assert_eq!(r.local_count, 0);
        assert_eq!(r.contributors.values().sum::<u32>(), 150);
        let job = r.summary();
        assert_eq!(job["placement"], "batch");
        assert_eq!(job["farm_calibration"], "off");
        assert_eq!(job["worker"], rig.lane.id.to_string());
        assert_eq!(job["home_frames"], 0);
    }

    #[tokio::test]
    async fn a_single_frame_batch_is_a_worker_unit() {
        let rig = rig(CPU, CPU, false);
        let mut run = rig
            .driver
            .home
            .start(batch(42..43, 10), GENERATION, scene())
            .unwrap()
            .unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        assert_eq!(render_offer(&rig, &mut run, &envelope).await, [1]);
        assert!(matches!(step(&mut run), Some(Ok(Event::Complete))));
        assert!(run.remote().is_some());
    }

    #[test]
    fn a_batch_names_why_no_worker_can_take_it() {
        // No grant for this session's generation.
        let rig = rig(CPU, CPU, false);
        assert_eq!(
            rig.driver.home.batch_worker([8; 16], Device::Cpu),
            Err("session_not_granted")
        );
        // Granted but a different compute class.
        assert_eq!(
            rig.driver.home.batch_worker(GENERATION, Device::Optix),
            Err("no_compatible_worker")
        );
        let mut optix = batch(0..2, 1);
        optix.recipe.device = Device::Optix;
        assert!(
            rig.driver
                .home
                .start(optix, GENERATION, scene())
                .unwrap()
                .is_none()
        );
        // Yielded to local work.
        rig.driver.credit(rig.lane, false).unwrap();
        assert_eq!(
            rig.driver.home.batch_worker(GENERATION, Device::Cpu),
            Err("local_priority")
        );
        // Gone.
        rig.driver.disconnect(rig.lane);
        assert_eq!(
            rig.driver.home.batch_worker(GENERATION, Device::Cpu),
            Err("worker_offline")
        );
        assert!(
            rig.driver
                .home
                .start(batch(0..2, 1), GENERATION, scene())
                .unwrap()
                .is_none()
        );
        // A batch is whole sequence frames only.
        let mut tile = batch(0..2, 1);
        tile.recipe.product = Product::Tile;
        assert!(rig.driver.home.start(tile, GENERATION, scene()).is_err());
    }

    #[tokio::test]
    async fn losing_the_bound_worker_fails_the_batch_without_a_home_render() {
        let mut rig = rig(CPU, CPU, false);
        let mut run = rig
            .driver
            .home
            .start(batch(0..6, 2), GENERATION, scene())
            .unwrap()
            .unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        let lease = rig.driver.take(&envelope).unwrap().unwrap();
        rig.driver
            .deliver(&envelope, lease.attempt, lease.units[0], png(1))
            .await
            .unwrap();
        assert!(matches!(step(&mut run), Some(Ok(Event::Verified { .. }))));
        rig.driver.disconnect(rig.lane);
        let detail = failure(&mut run);
        assert_eq!(detail["reason"], "worker_offline", "{detail}");
        assert_eq!(detail["worker"], rig.lane.id.to_string());
        assert_eq!(detail["verified"], 1);
        assert_eq!(detail["total"], 6);
        // The same machine reconnecting is a new connection: the batch stays failed.
        let mut lane = rig.lane;
        assert!(rig.driver.connect(&mut lane, None).unwrap());
        assert!(rig.driver.offer(lane).unwrap().is_none());
        assert_eq!(failure(&mut run)["reason"], "worker_offline");
        assert_eq!(rig.driver.home.lock().runs[&run.id()].local_count, 0);
        // Status keeps the failure, not the cancellation that fences the ended run.
        drop(run);
        let job = &rig.driver.home.snapshot()["jobs"][0];
        assert_eq!(job["stage"], "failed", "{job}");
        assert_eq!(job["ineligibility"]["reason"], "worker_offline", "{job}");
    }

    #[tokio::test]
    async fn another_workers_loss_never_taints_a_batch_bound_elsewhere() {
        let mut rig = rig(CPU, CPU, false);
        // Bound to the only worker connected at start.
        let mut run = rig
            .driver
            .home
            .start(batch(0..4, 1), GENERATION, scene())
            .unwrap()
            .unwrap();
        let other = second(&mut rig, 102, CPU);
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        let lease = rig.driver.take(&envelope).unwrap().unwrap();
        rig.driver.disconnect(other);
        assert!(
            step(&mut run).is_none(),
            "an unrelated loss failed the batch"
        );
        assert!(rig.driver.home.lock().runs[&run.id()].refusal.is_none());
        rig.driver
            .deliver(&envelope, lease.attempt, lease.units[0], png(0))
            .await
            .unwrap();
        assert!(matches!(step(&mut run), Some(Ok(Event::Verified { .. }))));
        // The bound worker's own failure is reported as itself, not as the other's loss.
        rig.driver.take(&envelope).unwrap().unwrap();
        rig.driver.decline(&envelope, Reason::Failed);
        let detail = failure(&mut run);
        assert_eq!(detail["reason"], "worker_render_failed", "{detail}");
        assert_eq!(detail["worker"], rig.lane.id.to_string());
        drop(run);
        let job = &rig.driver.home.snapshot()["jobs"][0];
        assert_eq!(job["stage"], "failed");
        assert_eq!(job["ineligibility"]["reason"], "worker_render_failed");
    }

    #[test]
    fn a_declined_batch_start_names_its_current_reason() {
        let mut rig = rig(CPU, CPU, false);
        // A usable worker: a start that still failed lost a race.
        assert_eq!(
            rig.driver
                .home
                .batch_refusal("shot", GENERATION, Device::Cpu),
            "worker_unavailable"
        );
        rig.driver.credit(rig.lane, false).unwrap();
        assert_eq!(
            rig.driver
                .home
                .batch_refusal("shot", GENERATION, Device::Cpu),
            "local_priority"
        );
        rig.driver.disconnect(rig.lane);
        assert_eq!(
            rig.driver
                .home
                .batch_refusal("shot", GENERATION, Device::Cpu),
            "worker_offline"
        );
        Arc::get_mut(&mut rig.driver.home.0).unwrap().check = Box::new(|_, _| false);
        assert_eq!(
            rig.driver
                .home
                .batch_refusal("shot", GENERATION, Device::Cpu),
            "session_closed"
        );
    }

    #[test]
    fn invalid_results_are_told_apart_from_lost_connections() {
        let corrupt = anyhow::Error::from(Invalid("chunk hash mismatch")).context("receive");
        assert!(Invalid::caused(&corrupt));
        let lost = anyhow::anyhow!("connection lost").context("receive");
        assert!(!Invalid::caused(&lost));
    }

    #[tokio::test]
    async fn a_loss_after_the_last_commit_cannot_fail_a_complete_batch() {
        let rig = rig(CPU, CPU, false);
        let mut run = rig
            .driver
            .home
            .start(batch(0..2, 1), GENERATION, scene())
            .unwrap()
            .unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        for n in 0..2 {
            let lease = rig.driver.take(&envelope).unwrap().unwrap();
            rig.driver
                .deliver(&envelope, lease.attempt, lease.units[0], png(n))
                .await
                .unwrap();
        }
        // Both receipts are durable but not yet delivered when the worker goes away.
        rig.driver.disconnect(rig.lane);
        for _ in 0..2 {
            assert!(matches!(step(&mut run), Some(Ok(Event::Verified { .. }))));
        }
        assert!(matches!(step(&mut run), Some(Ok(Event::Complete))));
        assert!(run.remote().is_some());
    }

    #[tokio::test]
    async fn a_failed_or_invalid_unit_fails_the_batch() {
        for reason in [Reason::Failed, Reason::Invalid, Reason::NoSandbox] {
            let rig = rig(CPU, CPU, false);
            let mut run = rig
                .driver
                .home
                .start(batch(0..3, 1), GENERATION, scene())
                .unwrap()
                .unwrap();
            let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
            rig.driver.fetch(&envelope).unwrap();
            // An earlier yield must not mask the real refusal.
            rig.driver.take(&envelope).unwrap().unwrap();
            rig.driver.yield_to_local(&envelope);
            assert!(step(&mut run).is_none());
            rig.driver.credit(rig.lane, true).unwrap();
            let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
            rig.driver.fetch(&envelope).unwrap();
            rig.driver.take(&envelope).unwrap().unwrap();
            rig.driver.decline(&envelope, reason);
            let detail = failure(&mut run);
            let expected = match reason {
                Reason::Failed => "worker_render_failed",
                Reason::Invalid => "invalid_result",
                _ => "no_sandbox",
            };
            assert_eq!(detail["reason"], expected, "{detail}");
            assert_eq!(rig.driver.home.lock().runs[&run.id()].local_count, 0);
        }
    }

    #[tokio::test]
    async fn a_yield_resumes_on_the_same_worker_within_the_wait_and_times_out_after() {
        let rig = rig(CPU, CPU, false);
        let mut run = rig
            .driver
            .home
            .start(batch(0..4, 1), GENERATION, scene())
            .unwrap()
            .unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        let lease = rig.driver.take(&envelope).unwrap().unwrap();
        rig.driver
            .deliver(&envelope, lease.attempt, lease.units[0], png(0))
            .await
            .unwrap();
        assert!(matches!(step(&mut run), Some(Ok(Event::Verified { .. }))));
        // Local priority on the worker: the batch waits, home renders nothing.
        rig.driver.take(&envelope).unwrap().unwrap();
        rig.driver.yield_to_local(&envelope);
        rig.driver.advance(wait() - Duration::from_secs(1));
        assert!(step(&mut run).is_none());
        // Credit returns in time: the same connection resumes. The released frame re-enters
        // the queue behind the untouched ones, as in a shared run.
        rig.driver.credit(rig.lane, true).unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        let lease = rig.driver.take(&envelope).unwrap().unwrap();
        assert_eq!(lease.units[0].ordinal, 2);
        rig.driver
            .deliver(&envelope, lease.attempt, lease.units[0], png(1))
            .await
            .unwrap();
        assert!(matches!(step(&mut run), Some(Ok(Event::Verified { .. }))));
        // A second yield that outlasts the wait fails the batch.
        rig.driver.take(&envelope).unwrap().unwrap();
        rig.driver.yield_to_local(&envelope);
        assert!(
            step(&mut run).is_none(),
            "the wait restarts after the yield"
        );
        rig.driver.advance(wait());
        let detail = failure(&mut run);
        assert_eq!(detail["reason"], "remote_timeout", "{detail}");
        assert_eq!(detail["worker_state"], "yielded");
        assert_eq!(detail["worker_reason"], "local_priority");
        assert_eq!(detail["verified"], 2);
        // A worker cannot lease after the wait, even with credit.
        rig.driver.credit(rig.lane, true).unwrap();
        assert!(rig.driver.offer(rig.lane).unwrap().is_none());
        assert_eq!(rig.driver.home.lock().runs[&run.id()].local_count, 0);
    }

    #[tokio::test]
    async fn a_batch_spends_the_home_attempt_on_its_worker_then_fails() {
        let rig = rig(CPU, CPU, false);
        let mut run = rig
            .driver
            .home
            .start(batch(0..1, 1), GENERATION, scene())
            .unwrap()
            .unwrap();
        for _ in 0..crate::scheduler::MAX_ATTEMPTS {
            rig.driver.credit(rig.lane, true).unwrap();
            let envelope = rig.driver.offer(rig.lane).unwrap().expect("retry offer");
            rig.driver.fetch(&envelope).unwrap();
            let lease = rig.driver.take(&envelope).unwrap().expect("attempt lease");
            assert_eq!(lease.units[0].ordinal, 0);
            rig.driver.yield_to_local(&envelope);
        }
        let detail = failure(&mut run);
        assert_eq!(detail["reason"], "attempt_limit", "{detail}");
        assert_eq!(detail["after"], "local_priority");
        assert_eq!(rig.driver.home.lock().runs[&run.id()].local_count, 0);
    }

    #[tokio::test]
    async fn the_first_lease_must_arrive_within_the_staging_wait() {
        let rig = rig(CPU, CPU, false);
        let mut run = rig
            .driver
            .home
            .start(batch(0..2, 1), GENERATION, scene())
            .unwrap()
            .unwrap();
        // Busy elsewhere (warming) but compatible: the batch waits for it.
        rig.driver
            .home
            .lock()
            .peers
            .get_mut(&rig.lane.id)
            .unwrap()
            .state = "rendering";
        rig.driver.advance(wait() - Duration::from_secs(1));
        assert!(step(&mut run).is_none());
        rig.driver.advance(Duration::from_secs(1));
        let detail = failure(&mut run);
        assert_eq!(detail["reason"], "remote_timeout", "{detail}");
        assert_eq!(detail["verified"], 0);
    }

    #[tokio::test]
    async fn cancelling_a_batch_fences_its_worker_and_home() {
        let rig = rig(CPU, CPU, false);
        let mut run = rig
            .driver
            .home
            .start(batch(0..4, 2), GENERATION, scene())
            .unwrap()
            .unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        let lease = rig.driver.take(&envelope).unwrap().unwrap();
        run.cancel();
        let Err(error) = run.next().await else {
            panic!("a cancelled batch delivered an event");
        };
        assert!(error.downcast_ref::<Failure>().is_none(), "{error:#}");
        assert!(
            rig.driver
                .deliver(&envelope, lease.attempt, lease.units[0], png(2))
                .await
                .is_err()
        );
        assert!(
            rig.driver
                .take(&envelope)
                .map_or(true, |lease| lease.is_none())
        );
        {
            let s = rig.driver.home.lock();
            assert_eq!(s.runs[&run.id()].local_count, 0);
            assert_eq!(s.runs[&run.id()].scheduler.verified(), 0);
        }
        drop(run);
        assert_eq!(rig.driver.home.snapshot()["jobs"][0]["stage"], "cancelled");
    }

    #[tokio::test]
    async fn revoking_the_session_grant_fails_the_batch() {
        let rig = rig(CPU, CPU, false);
        let mut run = rig
            .driver
            .home
            .start(batch(0..4, 2), GENERATION, scene())
            .unwrap()
            .unwrap();
        let envelope = rig.driver.offer(rig.lane).unwrap().unwrap();
        rig.driver.fetch(&envelope).unwrap();
        let lease = rig.driver.take(&envelope).unwrap().unwrap();
        assert!(rig.driver.home.revoke(&rig.lane.id.to_string()).unwrap());
        assert!(
            rig.driver
                .deliver(&envelope, lease.attempt, lease.units[0], png(2))
                .await
                .is_err()
        );
        assert_eq!(failure(&mut run)["reason"], "worker_revoked");
    }
}
