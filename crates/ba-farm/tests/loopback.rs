//! Real iroh endpoints, signed tickets, QUIC streams, FsStore and a durable
//! home journal. The only stand-in is the bounded, deterministic CPU pixel lane.
use anyhow::{Context, Result, ensure};
use ba_farm::{
    CancellationToken, Device, Id, Product, Recipe, Unit,
    broker::{Cohort, Event, Home, RunHandle},
    endpoint::Network,
    home::Server,
    invite::Invite,
    trust::{Role, Trust},
    wire::Reason,
    worker::{Renderer, Worker},
};
use ba_protocol::farm::RunSpec;
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    task::JoinHandle,
    time::{sleep, timeout},
};

const LAN: Network = Network {
    relay: false,
    mdns: false,
    loopback: true,
};
const CPU: Cohort = Cohort {
    abi: [4; 32],
    profile: [6; 32],
    device: Device::Cpu,
};
const GENERATION: Id = [9; 16];
const WAIT: Duration = Duration::from_secs(20);

fn spec() -> RunSpec {
    RunSpec {
        calibration: Default::default(),
        session: "film".into(),
        job: Some("job-1-3".into()),
        recipe: Recipe {
            device: Device::Cpu,
            product: Product::Sequence,
            width: 16,
            height: 16,
            percentage: 100,
            samples: 8,
        },
        frames: (-3..45).step_by(2).collect(),
        chunk_size: 2,
        placement: Default::default(),
    }
}

fn scene() -> Vec<u8> {
    // Independently verified leaves, including a short tail.
    let mut data = vec![57; 98_321];
    data[32_768] = 43;
    data[65_536] = 31;
    data[0..7].copy_from_slice(b"BLENDER");
    data
}

fn pixels(n: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut e = png::Encoder::new(&mut bytes, 16, 16);
        e.set_color(png::ColorType::Rgba);
        e.set_depth(png::BitDepth::Eight);
        e.write_header()
            .unwrap()
            .write_image_data(&[n as u8, 31, 37, 255].repeat(256))
            .unwrap();
    }
    bytes
}

#[derive(Default)]
struct Lane {
    calls: AtomicUsize,
    active: AtomicUsize,
    stopped: AtomicUsize,
    busy: AtomicBool,
    hold: AtomicBool,
    corrupt: AtomicBool,
    unavailable: AtomicBool,
    disk_full: AtomicBool,
    probe_error: AtomicBool,
}

struct Cpu(Arc<Lane>);
impl Renderer for Cpu {
    fn contained(&self) -> bool {
        !self.0.unavailable.load(SeqCst)
    }
    async fn warmup(&self) -> Result<(), Reason> {
        if self.0.disk_full.load(SeqCst) {
            Err(Reason::CacheFull)
        } else if self.0.probe_error.load(SeqCst) {
            Err(Reason::NoSandbox)
        } else {
            Ok(())
        }
    }
    fn busy(&self) -> bool {
        self.0.busy.load(SeqCst)
    }

    async fn render(
        &self,
        scene: Arc<tempfile::TempPath>,
        recipe: Recipe,
        unit: Unit,
        stop: CancellationToken,
    ) -> Result<Vec<u8>, Reason> {
        let mut magic = [0; 7];
        std::io::Read::read_exact(&mut std::fs::File::open(&*scene).unwrap(), &mut magic).unwrap();
        assert_eq!(&magic, b"BLENDER");
        assert_eq!(recipe, spec().recipe);
        self.0.calls.fetch_add(1, SeqCst);
        self.0.active.fetch_add(1, SeqCst);
        let delay = async {
            while self.0.hold.load(SeqCst) {
                sleep(Duration::from_millis(5)).await;
            }
            sleep(Duration::from_millis(8)).await;
        };
        let result = tokio::select! {
            _=stop.cancelled()=>{
                self.0.stopped.fetch_add(1,SeqCst);
                Err(Reason::Cancelled)
            }
            _=delay=>{
                let mut bytes=pixels(unit.ordinal);
                if self.0.corrupt.load(SeqCst) {bytes.truncate(19);}
                Ok(bytes)
            }
        };
        self.0.active.fetch_sub(1, SeqCst);
        result
    }
}

struct Rig {
    upgrading: Arc<AtomicBool>,
    home: Home,
    server: Server,
    dir: TempDir,
}
struct Client {
    worker: Arc<Worker<Cpu>>,
    lane: Arc<Lane>,
    task: JoinHandle<Result<()>>,
}

impl Client {
    async fn stop(self) -> Result<()> {
        self.task.abort();
        let _ = self.task.await;
        self.worker.shutdown().await
    }
}

fn trust(dir: &Path, name: &str, role: Role) -> Result<Trust> {
    Trust::open(&dir.join(name), role)
}

async fn wait(f: impl Fn() -> bool) -> Result<()> {
    timeout(WAIT, async {
        while !f() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("timed out waiting for farm transition")
}

impl Rig {
    async fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let upgrading = Arc::new(AtomicBool::new(false));
        let check = upgrading.clone();
        let home = Home::new(
            trust(dir.path(), "home", Role::Home)?,
            dir.path().join("jobs"),
            vec![CPU],
        )?
        .with_upgrade_check(move || check.load(SeqCst));
        let server = home.listen(LAN).await?;
        Ok(Self {
            upgrading,
            home,
            server,
            dir,
        })
    }

    async fn prepare(
        &self,
        name: &str,
        cohort: Cohort,
    ) -> Result<(Arc<Worker<Cpu>>, Arc<Lane>, Invite)> {
        let lane = Arc::new(Lane::default());
        let worker = Arc::new(
            Worker::bind(
                trust(self.dir.path(), name, Role::Worker)?,
                LAN,
                self.dir.path().join(format!("{name}-cas")),
                cohort,
                Cpu(lane.clone()),
            )
            .await?,
        );
        let ticket = self
            .home
            .host(worker.id(), GENERATION, self.server.address()?)?
            .context("invite")?;
        Ok((worker, lane, ticket))
    }

    async fn pair(&self, name: &str) -> Result<Client> {
        self.pair_with_limit(name, None).await
    }

    async fn pair_with_limit(&self, name: &str, limit: Option<u64>) -> Result<Client> {
        let (worker, lane, invite) = self.prepare(name, CPU).await?;
        let check = self.upgrading.clone();
        let worker = Arc::new(
            Arc::into_inner(worker)
                .unwrap()
                .with_scene_quota(limit)
                .with_upgrade_check(move || check.load(SeqCst)),
        );
        let session = worker.connect(Some(&invite.encode())).await?;
        let peer = worker.clone();
        let task = tokio::spawn(async move { peer.serve(session).await });
        wait(|| {
            self.home.snapshot()["workers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == worker.id().to_string() && p["state"] == "idle")
        })
        .await?;
        Ok(Client { worker, lane, task })
    }

    fn run(&self) -> Result<RunHandle> {
        self.home
            .start(spec(), GENERATION, scene())?
            .context("no eligible peers")
    }
}

async fn finish(mut run: RunHandle) -> Result<()> {
    let spec = spec();
    let mut verified = BTreeSet::new();
    timeout(WAIT, async {
        loop {
            match run.next().await? {
                Event::Render { attempt, unit } => {
                    sleep(Duration::from_millis(14)).await;
                    run.rendered(attempt, unit, pixels(unit.ordinal), 14)
                        .await?;
                }
                Event::Verified {
                    unit, png, done, ..
                } => {
                    ensure!(verified.insert(unit.ordinal), "double commit");
                    assert_eq!(done as usize, verified.len());
                    assert_eq!(unit.frame, spec.frames[unit.ordinal as usize]);
                    let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info()?;
                    let mut image = vec![0; reader.output_buffer_size().unwrap()];
                    reader.next_frame(&mut image)?;
                    assert_eq!(image[0], unit.ordinal as u8);
                }
                Event::Complete => break,
            }
        }
        ensure!(verified.len() == spec.frames.len(), "lost units");
        Ok(())
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quota_decline_has_byte_counts_on_both_ends() -> Result<()> {
    let rig = Rig::new().await?;
    let client = rig.pair_with_limit("limited", Some(1024)).await?;
    let bytes = scene();
    let len = bytes.len() as u64;
    let run = rig
        .home
        .start_stream(spec(), GENERATION, len, &bytes[..])?
        .unwrap();
    wait(|| rig.home.snapshot()["jobs"][0]["ineligibility"]["reason"] == "worker_quota").await?;
    for detail in [
        &rig.home.snapshot()["jobs"][0]["ineligibility"],
        &client.worker.snapshot()["workers"][0]["ineligibility"],
    ] {
        assert_eq!(detail["reason"], "worker_quota");
        assert_eq!(detail["required_bytes"], len);
        assert_eq!(detail["available_bytes"], 1024);
    }
    finish(run).await?;
    let status = rig.home.snapshot();
    assert_eq!(
        status["jobs"][0]["last_committed_frame"],
        spec().frames.last().copied().unwrap()
    );
    assert_eq!(status["jobs"][0]["ineligibility"]["reason"], "worker_quota");
    client.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_workers_and_home_share_a_stepped_sequence_and_warm_cas() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    let b = rig.pair("b").await?;
    for warm in [false, true] {
        finish(rig.run()?).await?;
        let status = rig.home.snapshot();
        let job = &status["jobs"][0];
        assert!(job["home_frames"].as_u64().unwrap() > 0, "{status}");
        assert_eq!(job["lanes"].as_array().unwrap().len(), 2, "{status}");
        assert_eq!(job["verified"], 24, "{status}");
        assert_eq!(job["retries"], 0, "{status}");
        if warm {
            assert_eq!(
                job["cache_hit_bytes"],
                (scene().len() * 2) as u64,
                "{status}"
            );
            assert!(
                job["input_bytes_sent"].as_u64().unwrap() < 65536,
                "{status}"
            );
        }
        wait(|| {
            rig.home.snapshot()["workers"]
                .as_array()
                .unwrap()
                .iter()
                .all(|p| p["state"] == "idle")
        })
        .await?;
        for peer in [&a, &b] {
            let status = peer.worker.snapshot();
            let lane = &status["workers"][0];
            assert_eq!(lane["path"], "direct");
            assert_eq!(lane["rtt_us"].as_u64().unwrap() / 1000, lane["rtt_ms"]);
            assert_eq!(lane["leased"], serde_json::json!([]));
        }
    }
    a.stop().await?;
    b.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disconnect_mid_lease_only_reissues_unfinished_frames() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    let b = rig.pair("b").await?;
    a.lane.hold.store(true, SeqCst);
    let run = rig.run()?;
    wait(|| a.lane.active.load(SeqCst) > 0).await?;
    a.stop().await?;
    finish(run).await?;
    assert!(rig.home.snapshot()["jobs"][0]["retries"].as_u64().unwrap() >= 1);
    b.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_stops_both_workers_and_fences_publication() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    let b = rig.pair("b").await?;
    a.lane.hold.store(true, SeqCst);
    b.lane.hold.store(true, SeqCst);
    let mut run = rig.run()?;
    wait(|| a.lane.active.load(SeqCst) > 0 && b.lane.active.load(SeqCst) > 0).await?;
    run.cancel();
    assert!(run.next().await.is_err());
    wait(|| a.lane.stopped.load(SeqCst) == 1 && b.lane.stopped.load(SeqCst) == 1).await?;
    assert_eq!(rig.home.snapshot()["jobs"][0]["verified"], 0);
    drop(run);
    a.stop().await?;
    b.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_priority_interrupts_a_lease_and_returns_credit_only_when_idle() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    a.lane.hold.store(true, SeqCst);
    let run = rig.run()?;
    wait(|| a.lane.active.load(SeqCst) > 0).await?;
    a.lane.busy.store(true, SeqCst);
    wait(|| rig.home.snapshot()["workers"][1]["reason"] == "local_priority").await?;
    assert_eq!(a.lane.stopped.load(SeqCst), 1);
    finish(run).await?;
    assert_eq!(a.lane.calls.load(SeqCst), 1);
    a.lane.busy.store(false, SeqCst);
    wait(|| rig.home.ready(GENERATION, Device::Cpu)).await?;
    a.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn binding_replay_revocation_and_generation_fences_precede_scene_access() -> Result<()> {
    let rig = Rig::new().await?;
    let (worker, lane, ticket) = rig.prepare("a", CPU).await?;
    let (wrong, _, wrong_ticket) = rig.prepare("b", CPU).await?;
    assert!(wrong.connect(Some(&ticket.encode())).await.is_err());
    assert!(rig.home.revoke(&hex::encode(wrong_ticket.id))?);
    assert!(wrong.connect(Some(&wrong_ticket.encode())).await.is_err());
    let text = ticket.encode();
    let session = worker.connect(Some(&text)).await?;
    let w = worker.clone();
    let task = tokio::spawn(async move { w.serve(session).await });
    wait(|| rig.home.ready(GENERATION, Device::Cpu)).await?;
    assert!(worker.connect(Some(&text)).await.is_err());
    assert!(rig.home.start(spec(), [8; 16], scene())?.is_none());
    assert!(rig.home.revoke(&worker.id().to_string())?);
    assert!(rig.home.start(spec(), GENERATION, scene())?.is_none());
    assert!(worker.connect(None).await.is_err());
    assert_eq!(lane.calls.load(SeqCst), 0);
    assert_eq!(worker.snapshot()["workers"][0]["input_bytes_sent"], 0);
    task.abort();
    worker.shutdown().await?;
    wrong.shutdown().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incompatible_build_receives_no_offer() -> Result<()> {
    let rig = Rig::new().await?;
    let (worker, lane, ticket) = rig
        .prepare(
            "stale",
            Cohort {
                abi: [2; 32],
                ..CPU
            },
        )
        .await?;
    let session = worker.connect(Some(&ticket.encode())).await?;
    assert!(timeout(WAIT, worker.serve(session)).await?.is_err());
    assert_eq!(rig.home.snapshot()["reason"], "abi_mismatch");
    assert!(!rig.home.ready(GENERATION, Device::Cpu));
    assert_eq!(lane.calls.load(SeqCst), 0);
    assert_eq!(worker.snapshot()["workers"][0]["input_bytes_sent"], 0);
    worker.shutdown().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupt_but_correctly_hashed_png_never_wins() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    a.lane.corrupt.store(true, SeqCst);
    finish(rig.run()?).await?;
    let snapshot = rig.home.snapshot();
    assert_eq!(snapshot["jobs"][0]["home_frames"], 24, "{snapshot}");
    assert_eq!(snapshot["jobs"][0]["retries"], 1, "{snapshot}");
    a.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stolen_ticket_cannot_authorize_a_different_tls_identity() -> Result<()> {
    use ba_farm::{
        endpoint::ALPN,
        iroh::SecretKey,
        wire::{Message, Reader, Writer},
    };
    let rig = Rig::new().await?;
    let (intended, _, invite) = rig.prepare("intended", CPU).await?;
    // Bypass the well-behaved worker's local binder: present the actual secret
    // to the home over an unrelated, fully authenticated QUIC connection.
    let stranger = LAN.bind(SecretKey::generate()).await?;
    assert!(
        timeout(
            WAIT,
            stranger.connect(rig.server.address()?, b"baku/render/2")
        )
        .await?
        .is_err()
    );
    let conn = stranger.connect(rig.server.address()?, ALPN).await?;
    let received = timeout(WAIT, async {
        let (mut tx, mut rx) = conn.open_bi().await?;
        Writer::new()
            .send(
                &mut tx,
                &Message::Pair {
                    invite_id: invite.id,
                    token: invite.token,
                },
            )
            .await?;
        Reader::new().recv(&mut rx).await
    })
    .await?;
    assert!(received.is_err());
    assert!(timeout(WAIT, conn.accept_uni()).await?.is_err());
    assert!(!rig.home.ready(GENERATION, Device::Cpu));
    stranger.close().await;
    // The wrong ID cannot burn the legitimate worker's ticket either.
    let text = invite.encode();
    let (a, b) = tokio::join!(intended.connect(Some(&text)), intended.connect(Some(&text)));
    assert_ne!(a.is_ok(), b.is_ok(), "one redemption must win");
    drop((a, b));
    intended.shutdown().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoke_kills_an_active_attempt_and_fences_the_old_epoch() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    a.lane.hold.store(true, SeqCst);
    let run = rig.run()?;
    wait(|| a.lane.active.load(SeqCst) == 1).await?;
    assert!(rig.home.revoke(&a.worker.id().to_string())?);
    wait(|| a.lane.stopped.load(SeqCst) == 1)
        .await
        .context("revoke did not stop compute")?;
    wait(|| a.task.is_finished())
        .await
        .context("revoked worker did not close")?;
    assert!(
        a.worker.home().is_none(),
        "revoked connection retained a grant"
    );
    assert!(a.worker.connect(None).await.is_err());
    finish(run).await?;
    let snapshot = rig.home.snapshot();
    assert_eq!(snapshot["jobs"][0]["home_frames"], 24);
    assert_eq!(snapshot["jobs"][0]["retries"], 1);
    a.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_reopens_the_store_but_never_reuses_an_attempt() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("persistent").await?;
    finish(rig.run()?).await?;
    let id = a.worker.id();
    a.stop().await?;
    wait(|| !rig.home.ready(GENERATION, Device::Cpu)).await?;
    let dir = rig.dir.path();
    let w = Arc::new(
        Worker::bind(
            trust(dir, "persistent", Role::Worker)?,
            LAN,
            dir.join("persistent-cas"),
            CPU,
            Cpu(Default::default()),
        )
        .await?,
    );
    assert_eq!(w.id(), id);
    let session = w.connect(None).await?;
    let peer = w.clone();
    let server = tokio::spawn(async move { peer.serve(session).await });
    wait(|| rig.home.ready(GENERATION, Device::Cpu)).await?;
    finish(rig.run()?).await?;
    assert_eq!(
        rig.home.snapshot()["jobs"][0]["cache_hit_bytes"],
        scene().len() as u64
    );
    server.abort();
    let _ = server.await;
    w.shutdown().await?;
    rig.server.shutdown().await
}

/// Replay a heterogeneous preview without touching a GPU. The physical
/// certification uses the same code with installed Cycles render children.
struct Candidate {
    pressure: AtomicBool,
    reject_optix: bool,
    drift: bool,
    calls: AtomicUsize,
}

struct Gpu(Arc<Candidate>, Device);
impl Renderer for Gpu {
    async fn warmup(&self) -> Result<(), Reason> {
        if self.0.pressure.load(SeqCst) {
            return Err(Reason::LocalPriority);
        }
        if self.1 == Device::Optix && self.0.reject_optix {
            return Err(Reason::Failed);
        }
        Ok(())
    }
    fn busy(&self) -> bool {
        false
    }
    async fn render(
        &self,
        _: Arc<tempfile::TempPath>,
        recipe: Recipe,
        unit: Unit,
        _: CancellationToken,
    ) -> Result<Vec<u8>, Reason> {
        assert_eq!(recipe.device, self.1);
        self.0.calls.fetch_add(1, SeqCst);
        sleep(Duration::from_millis(8)).await;
        Ok(pixels(if self.0.drift { 240 } else { unit.ordinal }))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn mixed_gpu_needs_a_matching_abi_and_an_accepted_real_frame() -> Result<()> {
    use ba_protocol::farm::Calibration;
    for (device, drift, policy) in [
        (Device::Metal, false, Calibration::Default),
        (Device::Metal, true, Calibration::Default),
        (Device::Metal, false, Calibration::Off),
        (Device::Cuda, false, Calibration::Strict),
        (Device::Hip, false, Calibration::Default),
        (Device::Oneapi, false, Calibration::Default),
    ] {
        let dir = tempfile::tempdir()?;
        let home = Home::new(
            trust(dir.path(), "host", Role::Home)?,
            dir.path().join("journal"),
            // CUDA is also available on home. An OptiX request must still
            // calibrate it as a different backend before distributing frames.
            vec![
                Cohort {
                    device: Device::Optix,
                    ..CPU
                },
                Cohort {
                    device: Device::Cuda,
                    profile: [8; 32],
                    ..CPU
                },
            ],
        )?
        .with_mixed_gpu_profiles(true);
        let server = home.listen(LAN).await?;
        let candidate = Arc::new(Candidate {
            pressure: AtomicBool::new(false),
            reject_optix: device == Device::Cuda,
            drift,
            calls: AtomicUsize::new(0),
        });
        // Simulate a Windows worker trying OptiX before CUDA. No lease or
        // scene bytes may be delivered on the failed probe.
        let retry = device == Device::Cuda;
        let initial = if retry { Device::Optix } else { device };
        let mut worker = Worker::bind(
            trust(dir.path(), "worker", Role::Worker)?,
            LAN,
            dir.path().join("cache"),
            Cohort {
                device: initial,
                profile: [7; 32],
                ..CPU
            },
            Gpu(candidate.clone(), initial),
        )
        .await?
        .with_probe_retry(retry);
        let invite = home
            .host(worker.id(), GENERATION, server.address()?)?
            .unwrap();
        let mut session = worker.connect(Some(&invite.encode())).await?;
        if retry {
            timeout(Duration::from_secs(5), worker.serve(session)).await??;
            assert!(worker.probe_failed());
            assert_eq!(worker.snapshot()["workers"][0]["input_bytes_sent"], 0);
            assert!(!home.ready(GENERATION, Device::Optix));
            worker.retry_probe(
                Cohort {
                    device,
                    profile: [8; 32],
                    ..CPU
                },
                false,
                |gpu| gpu.1 = device,
            )?;
            session = worker.connect(None).await?;
        }
        let worker = Arc::new(worker);
        let w = worker.clone();
        let task = tokio::spawn(async move { w.serve(session).await });
        wait(|| home.ready(GENERATION, Device::Optix)).await?;
        assert_eq!(home.snapshot()["workers"][1]["cycles"], device.backend());
        assert!(!home.ready(GENERATION, Device::Cpu));
        let mut run = spec();
        run.recipe.device = Device::Optix;
        run.calibration = policy;
        finish(home.start(run, GENERATION, scene())?.unwrap()).await?;
        let status = home.snapshot();
        let job = &status["jobs"][0];
        if policy == Calibration::Off {
            assert_eq!(job["calibration"], serde_json::json!([]));
            assert_eq!(
                candidate.calls.load(SeqCst) as u64,
                24 - job["home_frames"].as_u64().unwrap()
            );
        } else {
            let m = &job["calibration"][0];
            assert_eq!(m["accepted"], !drift, "{job}");
            assert_eq!(m["p99_99"], m["max"]);
            assert_eq!(m["outliers_gt32"].as_u64().unwrap() > 0, drift);
        }
        assert_eq!(job["verified"], 24, "probe counted as public frame");
        assert_eq!(job["provenance"].as_array().unwrap().len(), 24);
        if drift {
            assert_eq!(candidate.calls.load(SeqCst), 1);
            assert_eq!(job["home_frames"], 24);
        } else {
            assert!(candidate.calls.load(SeqCst) > 1);
            assert!(job["home_frames"].as_u64().unwrap() < 24);
            assert!(
                job["provenance"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f["cycles"] == device.backend())
            );
        }
        task.abort();
        let _ = task.await;
        worker.shutdown().await?;
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn cross_platform_cpu_profiles_are_opt_in_and_never_change_compute_class() -> Result<()> {
    for mixed in [false, true] {
        let dir = tempfile::tempdir()?;
        let home = Home::new(
            trust(dir.path(), "host", Role::Home)?,
            dir.path().join("journal"),
            vec![CPU],
        )?
        .with_mixed_profiles(mixed);
        let server = home.listen(LAN).await?;
        let worker = Arc::new(
            Worker::bind(
                trust(dir.path(), "worker", Role::Worker)?,
                LAN,
                dir.path().join("cache"),
                Cohort {
                    profile: [19; 32],
                    ..CPU
                },
                Cpu(Default::default()),
            )
            .await?,
        );
        let ticket = home
            .host(worker.id(), GENERATION, server.address()?)?
            .unwrap();
        let session = worker.connect(Some(&ticket.encode())).await?;
        let w = worker.clone();
        let task = tokio::spawn(async move { w.serve(session).await });
        if mixed {
            wait(|| home.ready(GENERATION, Device::Cpu)).await?;
            assert!(!home.ready(GENERATION, Device::Optix));
            finish(home.start(spec(), GENERATION, scene())?.unwrap()).await?;
            let snapshot = home.snapshot();
            assert_eq!(snapshot["jobs"][0]["calibration"][0]["accepted"], true);
            assert!(snapshot["jobs"][0]["home_frames"].as_u64().unwrap() < 24);
        } else {
            wait(|| home.snapshot()["reason"] == "abi_mismatch").await?;
            assert!(!home.ready(GENERATION, Device::Cpu));
            assert_eq!(worker.snapshot()["workers"][0]["input_bytes_sent"], 0);
        }
        task.abort();
        let _ = task.await;
        worker.shutdown().await?;
        server.shutdown().await?;
    }
    Ok(())
}

/// Optional full-size transport proof. The fast manifest test exercises the
/// same byte and leaf boundaries in CI without writing production-sized files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "streams 601 MiB of unique leaves via real QUIC and iroh-blobs"]
async fn large_scene_streams_to_a_verified_worker_spool() -> Result<()> {
    use std::io::Read;
    let rig = Rig::new().await?;
    let client = rig.pair("large").await?;
    let len = (601u64 << 20) + 7;
    // Unique leaf prefixes force a cold transfer of every byte.
    struct Source(u64);
    impl Read for Source {
        fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
            let pos = self.0;
            dst.fill(0);
            if pos == 0 {
                dst[..7].copy_from_slice(b"BLENDER");
            }
            if dst.len() >= 16 {
                dst[8..16].copy_from_slice(&pos.to_le_bytes());
            }
            self.0 += dst.len() as u64;
            Ok(dst.len())
        }
    }
    let run = rig
        .home
        .start_stream(spec(), GENERATION, len, Source(0))?
        .unwrap();
    timeout(Duration::from_secs(180), async {
        while client.lane.calls.load(SeqCst) == 0 {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    let job = &rig.home.snapshot()["jobs"][0];
    assert!(job["input_bytes_sent"].as_u64().unwrap() >= len, "{job}");
    assert_eq!(job["cache_hit_bytes"], 0);
    drop(run);
    client.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn upgrade_drains_exactly_one_live_lease_and_fences_new_runs() -> Result<()> {
    let rig = Rig::new().await?;
    let client = rig.pair("old").await?;
    client.lane.hold.store(true, SeqCst);
    let run = rig.run()?;
    wait(|| client.lane.active.load(SeqCst) == 1).await?;
    let units = client.worker.snapshot()["workers"][0]["leased"]
        .as_array()
        .unwrap()
        .len();
    assert!(units > 0);
    rig.upgrading.store(true, SeqCst);
    assert!(!rig.home.upgrade_ready());
    assert!(!client.worker.upgrade_ready());
    assert!(rig.home.start(spec(), GENERATION, scene())?.is_none());
    client.lane.hold.store(false, SeqCst);
    finish(run).await?;
    wait(|| client.task.is_finished()).await?;
    assert!(rig.home.upgrade_ready());
    assert!(client.worker.upgrade_ready());
    assert_eq!(client.lane.stopped.load(SeqCst), 0);
    assert_eq!(client.lane.calls.load(SeqCst), units);
    client.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn contended_factory_probe_keeps_gpu_identity_and_resumes_credit() -> Result<()> {
    for device in [Device::Metal, Device::Optix] {
        let dir = tempfile::tempdir()?;
        let cohort = Cohort { device, ..CPU };
        let home = Home::new(
            trust(dir.path(), "home", Role::Home)?,
            dir.path().join("runs"),
            vec![cohort],
        )?;
        let server = home.listen(LAN).await?;
        let lane = Arc::new(Candidate {
            pressure: AtomicBool::new(true),
            reject_optix: false,
            drift: false,
            calls: AtomicUsize::new(0),
        });
        let worker = Arc::new(
            Worker::bind(
                trust(dir.path(), "peer", Role::Worker)?,
                LAN,
                dir.path().join("cache"),
                cohort,
                Gpu(lane.clone(), device),
            )
            .await?
            .with_probe_retry(true),
        );
        let ticket = home
            .host(worker.id(), GENERATION, server.address()?)?
            .unwrap();
        let session = worker.connect(Some(&ticket.encode())).await?;
        let peer = worker.clone();
        let task = tokio::spawn(async move { peer.serve(session).await });
        wait(|| home.snapshot()["workers"][1]["reason"] == "local_priority").await?;
        for status in [
            &home.snapshot()["workers"][1],
            &worker.snapshot()["workers"][0],
        ] {
            assert_eq!(status["cycles"], device.backend());
            assert_eq!(status["state"], "yielded");
            assert_eq!(status["reason"], "local_priority");
        }
        assert!(!worker.probe_failed());
        assert!(!home.ready(GENERATION, device));
        lane.pressure.store(false, SeqCst);
        wait(|| home.ready(GENERATION, device)).await?;
        assert_eq!(home.snapshot()["workers"][1]["cycles"], device.backend());
        assert!(!worker.probe_failed());
        task.abort();
        let _ = task.await;
        worker.shutdown().await?;
        server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn readiness_failure_releases_connection_and_rechecks_same_lane() -> Result<()> {
    let rig = Rig::new().await?;
    let (worker, lane, ticket) = rig.prepare("late", CPU).await?;
    lane.unavailable.store(true, SeqCst);
    let session = worker.connect(Some(&ticket.encode())).await?;
    timeout(Duration::from_secs(5), worker.serve(session)).await??;
    assert!(!worker.probe_failed());
    lane.unavailable.store(false, SeqCst);
    lane.probe_error.store(true, SeqCst);
    let session = worker.connect(None).await?;
    timeout(Duration::from_secs(5), worker.serve(session)).await??;
    assert!(!worker.probe_failed());
    lane.probe_error.store(false, SeqCst);
    let session = worker.connect(None).await?;
    let peer = worker.clone();
    let task = tokio::spawn(async move { peer.serve(session).await });
    wait(|| rig.home.ready(GENERATION, Device::Cpu)).await?;
    Client { worker, lane, task }.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn verified_remote_frame_survives_decoder_slower_than_lease() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let decoding = Arc::new(AtomicBool::new(false));
    let first = decoding.clone();
    let home = Home::new(
        trust(dir.path(), "home", Role::Home)?,
        dir.path().join("runs"),
        vec![CPU],
    )?
    .with_decoder(move |data, size| {
        if !first.swap(true, SeqCst) {
            std::thread::sleep(ba_farm::leases::LEASE_TTL + Duration::from_secs(1));
        }
        ba_farm::png::canonical(data, size)
    });
    let server = home.listen(LAN).await?;
    let rig = Rig {
        home,
        server,
        dir,
        upgrading: Default::default(),
    };
    let peer = rig.pair("slow").await?;
    let run = rig.run()?;
    // No local render submitted yet: the first decode is the worker's.
    wait(|| decoding.load(SeqCst)).await?;
    finish(run).await?;
    let status = rig.home.snapshot();
    assert_eq!(status["jobs"][0]["retries"], 0, "{status}");
    peer.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn accepted_upload_fences_upgrade_through_fallback() -> Result<()> {
    let rig = Rig::new().await?;
    let upload = rig.home.reserve_upload().unwrap();
    rig.upgrading.store(true, SeqCst);
    assert!(rig.home.reserve_upload().is_none());
    assert!(!rig.home.upgrade_ready());
    assert!(
        timeout(Duration::from_millis(20), rig.home.drain())
            .await
            .is_err()
    );
    assert!(
        rig.home
            .start_stream(spec(), GENERATION, 1, &[0][..])?
            .is_none()
    );
    drop(upload);
    rig.home.drain().await;
    assert!(rig.home.upgrade_ready());
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn runtime_copy_refusal_is_neither_backend_failure_nor_contention() -> Result<()> {
    let rig = Rig::new().await?;
    let (worker, lane, ticket) = rig.prepare("full", CPU).await?;
    lane.disk_full.store(true, SeqCst);
    let session = worker.connect(Some(&ticket.encode())).await?;
    timeout(Duration::from_secs(5), worker.serve(session)).await??;
    assert!(!worker.probe_failed());
    assert_eq!(worker.snapshot()["workers"][0]["reason"], "cache_full");
    assert!(!rig.home.ready(GENERATION, Device::Cpu));
    worker.shutdown().await?;
    rig.server.shutdown().await
}

fn still() -> RunSpec {
    RunSpec {
        frames: vec![7],
        chunk_size: 1,
        placement: ba_protocol::farm::Placement::Remote,
        ..spec()
    }
}

/// Drive a one-unit run to completion; returns how many units home rendered.
async fn finish_still(run: &mut RunHandle) -> Result<usize> {
    let mut home = 0;
    timeout(WAIT, async {
        let mut verified = 0;
        loop {
            match run.next().await? {
                Event::Render { attempt, unit } => {
                    home += 1;
                    run.rendered(attempt, unit, pixels(unit.ordinal), 3).await?;
                }
                Event::Verified { unit, done, .. } => {
                    ensure!(done == 1 && unit.frame == 7, "unexpected receipt");
                    verified += 1;
                }
                Event::Complete => break,
            }
        }
        ensure!(verified == 1, "lost the still");
        Ok(home)
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_first_still_renders_on_the_worker_only() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    let mut run = rig.home.start(still(), GENERATION, scene())?.unwrap();
    assert_eq!(
        finish_still(&mut run).await?,
        0,
        "home duplicated the still"
    );
    let receipt = run.remote().context("worker receipt")?;
    assert_eq!(receipt.worker, a.worker.id().to_string());
    assert_eq!(receipt.device, Device::Cpu);
    assert!(receipt.exact);
    assert!(run.home_only().is_none());
    drop(run);
    let job = &rig.home.snapshot()["jobs"][0];
    assert_eq!(job["placement"], "remote", "{job}");
    assert_eq!(job["home_frames"], 0, "{job}");
    assert_eq!(a.lane.calls.load(SeqCst), 1);
    a.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_first_still_falls_back_home_after_an_invalid_result() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    a.lane.corrupt.store(true, SeqCst);
    let mut run = rig.home.start(still(), GENERATION, scene())?.unwrap();
    assert_eq!(finish_still(&mut run).await?, 1);
    assert!(run.remote().is_none());
    assert!(run.home_only().is_some());
    assert_eq!(a.lane.calls.load(SeqCst), 1);
    drop(run);
    a.stop().await?;
    rig.server.shutdown().await
}

/// A renderer that keeps a warm lane across offers, like the Windows GPU
/// launcher. It records each unit's spool path and every retirement.
#[derive(Default)]
struct Keep {
    scenes: std::sync::Mutex<Vec<std::path::PathBuf>>,
    retired: AtomicUsize,
    fail: AtomicBool,
    busy: AtomicBool,
}

struct Carry(Arc<Keep>);
impl Renderer for Carry {
    async fn retire(&self) {
        self.0.retired.fetch_add(1, SeqCst);
    }
    fn carries(&self, recipe: Recipe) -> bool {
        recipe.product == Product::Sequence
    }
    fn busy(&self) -> bool {
        self.0.busy.load(SeqCst)
    }
    async fn render(
        &self,
        scene: Arc<tempfile::TempPath>,
        _: Recipe,
        unit: Unit,
        _: CancellationToken,
    ) -> Result<Vec<u8>, Reason> {
        self.0.scenes.lock().unwrap().push(scene.to_path_buf());
        if self.0.fail.load(SeqCst) {
            return Err(Reason::Failed);
        }
        Ok(pixels(unit.ordinal))
    }
}

struct Warmed {
    worker: Arc<Worker<Carry>>,
    keep: Arc<Keep>,
    task: JoinHandle<Result<()>>,
}

impl Warmed {
    fn scenes(&self) -> Vec<std::path::PathBuf> {
        self.keep.scenes.lock().unwrap().clone()
    }
    fn carried(&self) -> u64 {
        self.worker.snapshot()["workers"][0]["warm_offers"]
            .as_u64()
            .unwrap()
    }
    fn input(&self) -> u64 {
        self.worker.snapshot()["workers"][0]["input_bytes_sent"]
            .as_u64()
            .unwrap()
    }
    async fn idle(&self, rig: &Rig) -> Result<()> {
        let id = self.worker.id().to_string();
        wait(|| {
            rig.home.snapshot()["workers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == id && p["state"] == "idle")
        })
        .await
    }
}

async fn pair_warm(rig: &Rig, name: &str) -> Result<Warmed> {
    let keep = Arc::new(Keep::default());
    let worker = Arc::new(
        Worker::bind(
            trust(rig.dir.path(), name, Role::Worker)?,
            LAN,
            rig.dir.path().join(format!("{name}-cas")),
            CPU,
            Carry(keep.clone()),
        )
        .await?,
    );
    let ticket = rig
        .home
        .host(worker.id(), GENERATION, rig.server.address()?)?
        .context("invite")?;
    let session = worker.connect(Some(&ticket.encode())).await?;
    let peer = worker.clone();
    let task = tokio::spawn(async move { peer.serve(session).await });
    let warmed = Warmed { worker, keep, task };
    warmed.idle(rig).await?;
    Ok(warmed)
}

fn other_scene() -> Vec<u8> {
    let mut data = scene();
    data[40_000] ^= 1;
    data
}

/// One remote still of `frame`; returns how many units home rendered.
async fn still_of(rig: &Rig, frame: i32, bytes: Vec<u8>) -> Result<usize> {
    let mut run = rig
        .home
        .start(
            RunSpec {
                frames: vec![frame],
                ..still()
            },
            GENERATION,
            bytes,
        )?
        .context("no eligible peers")?;
    let mut home = 0;
    timeout(WAIT, async {
        loop {
            match run.next().await? {
                Event::Render { attempt, unit } => {
                    home += 1;
                    run.rendered(attempt, unit, pixels(unit.ordinal), 3).await?;
                }
                Event::Verified { unit, .. } => ensure!(unit.frame == frame, "wrong frame"),
                Event::Complete => return Ok(home),
            }
        }
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identical_stills_reuse_the_warm_lane_only_on_one_connection() -> Result<()> {
    let rig = Rig::new().await?;
    let w = pair_warm(&rig, "warm").await?;
    assert_eq!(still_of(&rig, 7, scene()).await?, 0);
    assert_eq!(
        w.keep.retired.load(SeqCst),
        0,
        "a clean still keeps its lane"
    );
    let input = w.input();
    w.idle(&rig).await?;

    // Another frame of the byte-identical scene and recipe: same spool
    // handle, no retirement, no scene transfer.
    assert_eq!(still_of(&rig, 3, scene()).await?, 0);
    let scenes = w.scenes();
    assert_eq!(scenes.len(), 2);
    assert_eq!(scenes[0], scenes[1], "the verified scene was carried");
    assert_eq!(w.keep.retired.load(SeqCst), 0);
    assert_eq!(w.carried(), 1);
    assert!(w.input() - input < scene().len() as u64 / 4);
    w.idle(&rig).await?;

    // A different scene retires the lane before staging and starts cold.
    assert_eq!(still_of(&rig, 7, other_scene()).await?, 0);
    let scenes = w.scenes();
    assert_ne!(scenes[2], scenes[0]);
    assert_eq!(w.keep.retired.load(SeqCst), 1);
    assert_eq!(w.carried(), 1);
    w.idle(&rig).await?;

    // Revocation ends the connection, which retires whatever was kept.
    assert!(rig.home.revoke(&w.worker.id().to_string())?);
    wait(|| w.task.is_finished()).await?;
    assert_eq!(w.keep.retired.load(SeqCst), 2);
    w.worker.shutdown().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_or_pressured_stills_never_leave_a_warm_lane() -> Result<()> {
    let rig = Rig::new().await?;
    let w = pair_warm(&rig, "warm").await?;
    w.keep.fail.store(true, SeqCst);
    assert_eq!(still_of(&rig, 7, scene()).await?, 1, "home fell back");
    let failed = w.keep.retired.load(SeqCst);
    assert!(failed >= 1, "a failed unit retires the lane");
    w.keep.fail.store(false, SeqCst);
    w.idle(&rig).await?;

    // The failed offer kept nothing: the identical still stages afresh.
    let home = still_of(&rig, 7, scene()).await?;
    assert_eq!(home, 0, "{}\n{}", rig.home.snapshot(), w.worker.snapshot());
    assert_eq!(w.carried(), 0);
    let scenes = w.scenes();
    assert_ne!(scenes.last(), scenes.first());
    w.idle(&rig).await?;
    assert_eq!(still_of(&rig, 9, scene()).await?, 0);
    assert_eq!(w.carried(), 1);
    let carried = w.keep.retired.load(SeqCst);
    w.idle(&rig).await?;

    // Local pressure between offers retires the kept lane at once, and
    // the next identical still starts cold.
    w.keep.busy.store(true, SeqCst);
    wait(|| w.keep.retired.load(SeqCst) > carried).await?;
    let id = w.worker.id().to_string();
    wait(|| {
        rig.home.snapshot()["workers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == id && p["state"] == "yielded")
    })
    .await?;
    w.keep.busy.store(false, SeqCst);
    w.idle(&rig).await?;
    assert_eq!(still_of(&rig, 7, scene()).await?, 0);
    assert_eq!(w.carried(), 1, "pressure dropped the warm scene");
    let scenes = w.scenes();
    assert_ne!(scenes[scenes.len() - 1], scenes[scenes.len() - 2]);
    w.task.abort();
    let _ = w.task.await;
    w.worker.shutdown().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renderer_that_does_not_carry_retires_after_every_offer() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    for frame in [7, 3] {
        assert_eq!(still_of(&rig, frame, scene()).await?, 0);
        wait(|| rig.home.ready(GENERATION, Device::Cpu)).await?;
    }
    assert_eq!(a.worker.snapshot()["workers"][0]["warm_offers"], 0);
    assert_eq!(a.lane.calls.load(SeqCst), 2);
    a.stop().await?;
    rig.server.shutdown().await
}

// --------------------------------------------------------------------------- //
// Remote-only batches: one bound worker, never home
// --------------------------------------------------------------------------- //

fn batch(frames: usize) -> RunSpec {
    RunSpec {
        frames: (0..frames as i32).collect(),
        chunk_size: 64,
        calibration: ba_protocol::farm::Calibration::Off,
        placement: ba_protocol::farm::Placement::Batch,
        ..spec()
    }
}

/// Drive a batch to its end. Home is never asked to render; returns the verified ordinals
/// or the broker's failure detail.
async fn finish_batch(
    run: &mut RunHandle,
    total: usize,
) -> Result<Result<BTreeSet<u32>, serde_json::Value>> {
    let mut verified = BTreeSet::new();
    timeout(WAIT, async {
        loop {
            match run.next().await {
                Ok(Event::Render { unit, .. }) => {
                    anyhow::bail!("home was asked to render frame {}", unit.frame)
                }
                Ok(Event::Verified {
                    unit, png, done, ..
                }) => {
                    ensure!(verified.insert(unit.ordinal), "double commit");
                    assert_eq!(done as usize, verified.len());
                    let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info()?;
                    let mut image = vec![0; reader.output_buffer_size().unwrap()];
                    reader.next_frame(&mut image)?;
                    assert_eq!(image[0], unit.ordinal as u8);
                }
                Ok(Event::Complete) => {
                    ensure!(verified.len() == total, "lost units");
                    return Ok(Ok(verified));
                }
                Err(error) => {
                    return match error.downcast_ref::<ba_farm::broker::Failure>() {
                        Some(failure) => Ok(Err(failure.0.clone())),
                        None => Err(error),
                    };
                }
            }
        }
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_batch_streams_many_leases_to_one_worker_and_none_home() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    let b = rig.pair("b").await?;
    let mut run = rig
        .home
        .start(batch(70), GENERATION, scene())?
        .context("batch")?;
    finish_batch(&mut run, 70)
        .await?
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let receipt = run.remote().context("worker receipt")?;
    let (bound, idle) = if receipt.worker == a.worker.id().to_string() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    assert_eq!(receipt.worker, bound.worker.id().to_string());
    assert!(receipt.exact);
    drop(run);
    let job = &rig.home.snapshot()["jobs"][0];
    assert_eq!(job["placement"], "batch", "{job}");
    assert_eq!(job["home_frames"], 0, "{job}");
    assert_eq!(job["verified"], 70, "{job}");
    assert_eq!(job["retries"], 0, "{job}");
    assert_eq!(job["lanes"].as_array().unwrap().len(), 1, "{job}");
    assert_eq!(job["worker"], receipt.worker, "{job}");
    assert_eq!(bound.lane.calls.load(SeqCst), 70);
    assert_eq!(
        idle.lane.calls.load(SeqCst),
        0,
        "a second worker took batch frames"
    );
    // One staging: the scene crossed once for the whole batch.
    assert!(
        job["input_bytes_sent"].as_u64().unwrap() < 2 * scene().len() as u64,
        "{job}"
    );
    a.stop().await?;
    b.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_batch_fails_without_home_frames_on_an_invalid_result() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    a.lane.corrupt.store(true, SeqCst);
    let mut run = rig
        .home
        .start(batch(5), GENERATION, scene())?
        .context("batch")?;
    let detail = finish_batch(&mut run, 5)
        .await?
        .expect_err("corrupt batch succeeded");
    // The refused result, not the conversation it ended.
    assert_eq!(detail["reason"], "invalid_result", "{detail}");
    assert_eq!(detail["worker"], a.worker.id().to_string());
    assert_eq!(detail["verified"], 0);
    drop(run);
    let job = &rig.home.snapshot()["jobs"][0];
    assert_eq!(job["home_frames"], 0);
    assert_eq!(job["stage"], "failed", "{job}");
    assert_eq!(
        a.lane.calls.load(SeqCst),
        1,
        "no retry after a refused result"
    );
    a.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn losing_the_batch_worker_mid_lease_fails_and_never_moves_to_another() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    a.lane.hold.store(true, SeqCst);
    let mut run = rig
        .home
        .start(batch(8), GENERATION, scene())?
        .context("batch")?;
    // The batch binds `a` at start; `b` pairs afterwards and must stay idle.
    let b = rig.pair("b").await?;
    wait(|| a.lane.active.load(SeqCst) > 0).await?;
    a.stop().await?;
    let detail = finish_batch(&mut run, 8)
        .await?
        .expect_err("lost batch succeeded");
    assert_eq!(detail["reason"], "worker_offline", "{detail}");
    drop(run);
    assert_eq!(rig.home.snapshot()["jobs"][0]["home_frames"], 0);
    assert_eq!(b.lane.calls.load(SeqCst), 0);
    b.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_a_remote_batch_stops_its_worker() -> Result<()> {
    let rig = Rig::new().await?;
    let a = rig.pair("a").await?;
    a.lane.hold.store(true, SeqCst);
    let mut run = rig
        .home
        .start(batch(8), GENERATION, scene())?
        .context("batch")?;
    wait(|| a.lane.active.load(SeqCst) > 0).await?;
    run.cancel();
    let Err(error) = run.next().await else {
        anyhow::bail!("a cancelled batch delivered an event");
    };
    assert!(error.downcast_ref::<ba_farm::broker::Failure>().is_none());
    wait(|| a.lane.stopped.load(SeqCst) == 1).await?;
    assert_eq!(rig.home.snapshot()["jobs"][0]["verified"], 0);
    drop(run);
    assert_eq!(rig.home.snapshot()["jobs"][0]["home_frames"], 0);
    a.stop().await?;
    rig.server.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn back_to_back_batches_and_stills_reuse_one_warm_lane() -> Result<()> {
    let rig = Rig::new().await?;
    let w = pair_warm(&rig, "warm").await?;
    let mut run = rig
        .home
        .start(batch(3), GENERATION, scene())?
        .context("batch")?;
    finish_batch(&mut run, 3)
        .await?
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    drop(run);
    assert_eq!(
        w.keep.retired.load(SeqCst),
        0,
        "a clean batch keeps its lane"
    );
    w.idle(&rig).await?;
    // The next batch of the identical scene carries the verified spool.
    let mut run = rig
        .home
        .start(batch(4), GENERATION, scene())?
        .context("batch")?;
    finish_batch(&mut run, 4)
        .await?
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    drop(run);
    let scenes = w.scenes();
    assert_eq!(scenes.len(), 7);
    assert!(
        scenes.iter().all(|s| *s == scenes[0]),
        "one spool for both batches"
    );
    assert_eq!(w.carried(), 1);
    assert_eq!(w.keep.retired.load(SeqCst), 0);
    w.idle(&rig).await?;
    // A still of the same scene still reuses it too.
    assert_eq!(still_of(&rig, 2, scene()).await?, 0);
    assert_eq!(w.carried(), 2);
    w.task.abort();
    let _ = w.task.await;
    w.worker.shutdown().await?;
    rig.server.shutdown().await
}
