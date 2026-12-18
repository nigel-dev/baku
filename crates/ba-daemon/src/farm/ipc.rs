//! Local, owner-only broker boundary. The actor streams an exact copy and
//! receives bytes by ordinal. Neither endpoint accepts user output paths.
use anyhow::{Context, Result, bail, ensure};
use ba_commands::handlers::jobs;
use ba_farm::{
    Hash, Id, MAX_IMAGE, Unit,
    broker::{Event, Home, RunHandle},
};
use ba_protocol::{
    CommandError, ErrorCode,
    farm::{FarmClient, Outcome, Placement, RemoteReceipt, RenderLane, RunSpec},
    read_frame_with_limit,
    transport::{self, Stream},
    write_frame_with_limit,
};
use ba_supervisor::{durable, farm};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs,
    io::{Read, Write},
    net::Shutdown,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::Semaphore};

const REQUEST_LIMIT: usize = 1 << 20;
const INITIAL: Duration = Duration::from_secs(10);
const RENDER: Duration = Duration::from_secs(620);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Open {
    Start {
        #[serde(default)]
        actor: Option<Actor>,
        spec: RunSpec,
        generation: Id,
        bytes: u64,
    },
    LocalOnly {
        reason: String,
    },
}

// The ABI binds the build, shim and colour configuration. The profile
// additionally binds native binaries, device and driver on this machine.
#[derive(Serialize, Deserialize, Clone, Copy)]
struct Actor {
    abi: Hash,
    profile: Hash,
}

impl Actor {
    fn current(device: ba_farm::Device) -> Result<Self> {
        let policy = super::Policy::load(&super::trust_dir()?)?;
        let cohort = super::launcher::cohort(device, policy.mixed(device))?;
        Ok(Self {
            abi: cohort.abi,
            profile: cohort.profile,
        })
    }
}

fn compatible(home: &Home, actor: Option<Actor>, device: ba_farm::Device) -> bool {
    actor.is_some_and(|a| {
        home.exact(
            ba_farm::broker::Cohort {
                abi: a.abi,
                profile: a.profile,
                device,
            },
            device,
        )
    })
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Local,
    DiskFull {
        required: u64,
        available: u64,
    },
    Upload,
    Render {
        attempt: Id,
        unit: Unit,
    },
    Verified {
        unit: Unit,
        bytes: u64,
        elapsed_ms: u64,
        done: u32,
    },
    Complete(Option<ba_farm::Device>, Option<serde_json::Value>),
    /// Replaces `Complete` only for a remote-first run that a worker
    /// rendered, so an actor that never asks for one never receives it.
    Remote(RemoteReceipt),
    SplitStarted,
    /// Only for a [`Placement::Batch`] run, which no older actor sends: why the broker
    /// stopped it, before the upload or after. Nothing was or will be rendered at home.
    Failed(serde_json::Value),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pixels {
    started_us: u64,
    ended_us: u64,
    attempt: Id,
    unit: Unit,
    bytes: u64,
    elapsed_ms: u64,
}

pub(super) fn read<T: DeserializeOwned>(s: &mut Stream) -> Result<T> {
    read_frame_with_limit(s, REQUEST_LIMIT)?.context("broker closed")
}
pub(super) fn write<T: Serialize>(s: &mut Stream, m: &T) -> Result<()> {
    Ok(write_frame_with_limit(s, m, REQUEST_LIMIT)?)
}
fn body(s: &mut impl Read, n: u64, max: usize) -> Result<Vec<u8>> {
    ensure!((1..=max as u64).contains(&n), "invalid bulk length");
    let mut data = vec![0; n as usize];
    s.read_exact(&mut data)?;
    Ok(data)
}

fn check_owner(s: &Stream) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
        let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: the socket stays open and cred has exactly the reported capacity.
        let rc = unsafe {
            libc::getsockopt(
                s.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                cred.as_mut_ptr().cast(),
                &mut size,
            )
        };
        ensure!(
            rc == 0 && size as usize == std::mem::size_of::<libc::ucred>(),
            "missing peer identity"
        );
        // SAFETY: SO_PEERCRED returned a complete ucred.
        ensure!(
            unsafe { cred.assume_init() }.uid == ba_supervisor::paths::effective_uid(),
            "wrong peer"
        );
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: both output pointers are valid for the call.
        ensure!(
            unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) } == 0
                && uid == ba_supervisor::paths::effective_uid(),
            "wrong peer"
        );
    }
    s.set_read_timeout(Some(INITIAL))?;
    s.set_write_timeout(Some(INITIAL))?;
    Ok(())
}

pub(super) fn cap_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".cap");
    p.into()
}

pub(super) fn connect(path: &Path) -> Result<Stream> {
    let mut s = transport::connect(path)?;
    check_owner(&s)?;
    let cap = fs::read(cap_path(path))?;
    ensure!(cap.len() == 32, "invalid broker capability");
    s.write_all(&cap)?;
    Ok(s)
}

pub(super) struct Listener {
    path: PathBuf,
    cap: Hash,
    inner: transport::Listener,
}

impl Listener {
    /// Caller already holds the exclusive identity and runtime locks.
    pub fn bind(path: PathBuf, cap: Hash) -> Result<Self> {
        transport::remove_endpoint(&path)?;
        let inner = transport::bind(&path)?;
        durable::write_atomic(&cap_path(&path), &cap)?;
        Ok(Self { path, cap, inner })
    }

    pub fn accept(&self) -> Result<Stream> {
        let (mut s, _) = self.inner.accept()?;
        check_owner(&s)?;
        let mut given = [0; 32];
        s.read_exact(&mut given)?;
        ensure!(given == self.cap, "invalid broker capability");
        Ok(s)
    }

    pub fn sessions(self, root: PathBuf, home: Home) {
        let rt = Handle::current();
        let slots = Arc::new(Semaphore::new(16));
        thread::spawn(move || {
            loop {
                let Ok(s) = self.accept() else { continue };
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                let (root, home, rt) = (root.clone(), home.clone(), rt.clone());
                thread::spawn(move || {
                    let _slot = slot;
                    let _ = session(s, &root, &home, &rt);
                });
            }
        });
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = transport::remove_endpoint(&self.path);
        let _ = fs::remove_file(cap_path(&self.path));
    }
}

fn session(mut s: Stream, root: &Path, home: &Home, rt: &Handle) -> Result<()> {
    let (actor, spec, generation, size) = match read::<Open>(&mut s)? {
        Open::LocalOnly { reason } => {
            home.local_only(&reason);
            return Ok(());
        }
        Open::Start {
            actor,
            spec,
            generation,
            bytes,
        } => (actor, spec, generation, bytes),
    };
    ensure!(
        farm::generation(root, &spec.session)? == Some(generation),
        "stale generation"
    );
    let batch = spec.placement.remote_only();
    if batch {
        // Refuse with a reason before any scene byte moves.
        let refusal = if !compatible(home, actor, spec.recipe.device) {
            Some("abi_mismatch")
        } else {
            home.batch_worker(generation, spec.recipe.device).err()
        };
        if let Some(reason) = refusal {
            return write(
                &mut s,
                &Reply::Failed(serde_json::json!({ "reason": reason })),
            );
        }
    } else if !compatible(home, actor, spec.recipe.device)
        || !home.ready(generation, spec.recipe.device)
    {
        return write(&mut s, &Reply::Local);
    }
    let available = home.available_bytes()?;
    if size > available {
        return write(
            &mut s,
            &Reply::DiskFull {
                required: size,
                available,
            },
        );
    }
    let Some(upload) = home.reserve_upload() else {
        if batch {
            let refusal = serde_json::json!({ "reason": "broker_upgrading" });
            return write(&mut s, &Reply::Failed(refusal));
        }
        return write(&mut s, &Reply::Local);
    };
    write(&mut s, &Reply::Upload)?;
    let split = matches!(spec.recipe.product, ba_farm::Product::Split { .. });
    let (session_name, device) = (spec.session.clone(), spec.recipe.device);
    let Some(mut run) = home.start_stream(spec, generation, size, &mut s)? else {
        if batch {
            // The scene arrived but the worker went away or the broker began draining.
            let reason = home.batch_refusal(&session_name, generation, device);
            return write(
                &mut s,
                &Reply::Failed(serde_json::json!({ "reason": reason })),
            );
        }
        return write(&mut s, &Reply::Local);
    };
    drop(upload);
    configure_delivery(&s)?;
    if split {
        wait_for_home_range(&mut s)?;
    }
    let (send, rx) = mpsc::sync_channel(1);
    let input = Arc::new(s.try_clone()?);
    let reader = input.clone();
    let (id, owner) = (run.id(), home.clone());
    // A disappearing actor cancels the run even if the broker is blocked
    // waiting for a remote frame or the local Blender call has not returned.
    let pump = thread::spawn(move || {
        let mut reader = &*reader;
        while let Ok(Some(p)) = read_frame_with_limit::<_, Pixels>(&mut reader, REQUEST_LIMIT) {
            let Ok(bytes) = body(&mut reader, p.bytes, MAX_IMAGE) else {
                break;
            };
            if send.try_send((p, bytes)).is_err() {
                break;
            }
        }
        owner.cancel(id);
    });
    let result = drive(&mut run, &mut s, &rx, rt).inspect_err(|error| {
        // Tell the actor why, rather than only closing the socket.
        if batch && let Some(failure) = error.downcast_ref::<ba_farm::broker::Failure>() {
            let _ = write(&mut s, &Reply::Failed(failure.0.clone()));
        }
    });
    drop(run);
    transport::interrupt(&input, Shutdown::Both);
    let _ = pump.join();
    result
}

// Workers can lease the published run immediately. Leave an early carrier in the
// journal, not a blocked socket write, until the actor can read it. EOF cancels.
fn wait_for_home_range(s: &mut Stream) -> Result<()> {
    write(s, &Reply::SplitStarted)?;
    ensure!(read::<bool>(s)?, "split range not ready");
    Ok(())
}

fn configure_delivery(s: &Stream) -> std::io::Result<()> {
    // EOF still cancels a remote-only tail. Only drive's outstanding
    // Render request has a Pixels deadline, including its bulk body.
    s.set_read_timeout(None)?;
    s.set_write_timeout(Some(RENDER))
}

fn drive(
    run: &mut RunHandle,
    s: &mut Stream,
    rx: &mpsc::Receiver<(Pixels, Vec<u8>)>,
    rt: &Handle,
) -> Result<()> {
    loop {
        match rt.block_on(run.next())? {
            Event::Render { attempt, unit } => {
                write(s, &Reply::Render { attempt, unit })?;
                let start = Instant::now();
                loop {
                    match rx.recv_timeout(Duration::from_secs(3)) {
                        Ok((p, data)) => {
                            ensure!(p.attempt == attempt && p.unit == unit, "wrong local unit");
                            rt.block_on(run.rendered(attempt, unit, data, p.elapsed_ms))?;
                            run.local_interval(unit, p.started_us, p.ended_us);
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout)
                            if start.elapsed() < RENDER && run.renew(attempt) =>
                        {
                            continue;
                        }
                        _ => bail!("actor lost"),
                    }
                }
            }
            Event::Verified {
                unit,
                png,
                elapsed_ms,
                done,
            } => {
                write(
                    s,
                    &Reply::Verified {
                        unit,
                        bytes: png.len() as u64,
                        elapsed_ms,
                        done,
                    },
                )?;
                s.write_all(&png)?;
            }
            Event::Complete => {
                return match run.remote() {
                    Some(receipt) => write(s, &Reply::Remote(receipt)),
                    None => write(s, &Reply::Complete(run.mixed(), run.home_only())),
                };
            }
        }
    }
}

/// The longest the actor waits for the broker's next reply once the scene is uploaded. A
/// shared run hears from its own home lane or a verified unit within one unit's render. A
/// remote-first still may stay silent while a worker stages the scene (the broker's bounded
/// wait, after which no worker may lease it). Rendering, result transfer and receipt verification
/// then each have a separate 600 s budget. Cancellation interrupts the socket immediately.
fn reply_deadline(remote: bool, scene_bytes: u64) -> Duration {
    if remote {
        ba_farm::broker::remote_wait(scene_bytes) + RENDER * 3
    } else {
        RENDER
    }
}

/// A remote-only batch the broker stopped. Cancellation stays a cancellation.
fn batch_failed(detail: serde_json::Value) -> CommandError {
    if jobs::is_cancelled() {
        return CommandError::new(ErrorCode::JobCancelled, "Render cancelled");
    }
    let reason = detail["reason"].as_str().unwrap_or("worker_unavailable");
    let progress = match (detail["verified"].as_u64(), detail["total"].as_u64()) {
        (Some(done), Some(total)) => format!(" after {done} of {total} frames were verified"),
        _ => String::new(),
    };
    CommandError::new(
        ErrorCode::InvalidState,
        format!(
            "The remote batch stopped ({reason}){progress}; nothing was rendered or published here"
        ),
    )
    .with_hint(ba_commands::render_plan::remote_hint(reason))
    .with_details(detail)
}

pub(super) struct Client {
    pub root: PathBuf,
    pub session: String,
}

fn failed(error: impl std::fmt::Display) -> CommandError {
    if jobs::is_cancelled() {
        CommandError::new(ErrorCode::JobCancelled, "Render cancelled")
    } else {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Render broker lost the run before publication: {error}"),
        )
        .with_hint("Check ba status and retry the render.")
    }
}

/// The broker owns its own lease and connection deadlines. Bound only the
/// blocking exchange by these events; a local Blender call stays timed.
fn broker_wait<T>(exchange: impl FnOnce() -> T) -> T {
    let Some(scope) = jobs::current_scope() else {
        return exchange();
    };
    scope.emit_stage(super::WAIT_STAGE);
    let result = exchange();
    scope.emit_stage(super::RESUME_STAGE);
    result
}

impl FarmClient for Client {
    fn available(&self, session: &str) -> bool {
        self.ineligible(session).is_none()
    }

    fn ineligible(&self, _: &str) -> Option<&'static str> {
        if !matches!(farm::generation(&self.root, &self.session), Ok(Some(_))) {
            return Some("session_not_granted");
        }
        let Some(snapshot) = farm::snapshot(&self.root, true) else {
            return Some("broker_offline");
        };
        if snapshot["role"] != "home" {
            return Some("broker_unavailable");
        }
        if snapshot["stale"] != false {
            return Some("stale_broker");
        }
        let mut reason = "worker_offline";
        for worker in snapshot["workers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["id"] != "home")
        {
            match worker["state"].as_str() {
                Some("idle") => return None,
                Some("offline") => (),
                _ if worker["reason"] == "no_sandbox" => reason = "no_sandbox",
                _ => reason = "worker_busy",
            }
        }
        Some(reason)
    }

    fn local_only(&self, _: &str, reason: &'static str) {
        if let Ok(mut s) = connect(&farm::session_path(&self.root)) {
            let _ = write(
                &mut s,
                &Open::LocalOnly {
                    reason: reason.into(),
                },
            );
        }
    }

    fn run(
        &self,
        spec: &RunSpec,
        scene: &[u8],
        lane: &mut dyn RenderLane,
    ) -> Result<Outcome, CommandError> {
        let Ok(Some(generation)) = farm::generation(&self.root, &self.session) else {
            return Ok(Outcome::Local("session_not_granted"));
        };
        let Ok(actor) = Actor::current(spec.recipe.device) else {
            return Ok(Outcome::Local("no_compatible_worker"));
        };
        let Ok(mut socket) = connect(&farm::session_path(&self.root)) else {
            return Ok(Outcome::Local("broker_offline"));
        };
        let mut spec = spec.clone();
        spec.session.clone_from(&self.session);
        // A synchronous GPU replica has a private progress scope but no
        // public job ID. Background invocations carry the actor's real ID.
        if spec.job.as_deref() == Some("render") {
            spec.job = None;
        }
        let total = spec.frames.len() as i32;
        let batch = spec.placement == Placement::Batch;
        let remote = spec.placement == Placement::Remote || batch;
        let split = matches!(spec.recipe.product, ba_farm::Product::Split { .. });
        let open = Open::Start {
            actor: Some(actor),
            spec,
            generation,
            bytes: scene.len() as u64,
        };
        write(&mut socket, &open).map_err(failed)?;
        let first = match broker_wait(|| read::<Reply>(&mut socket)) {
            Ok(reply) => reply,
            // Nothing was uploaded. A broker that predates remote placement
            // refuses the unknown field by closing, so render here instead. A
            // batch never renders here: its caller reports the refusal (an older
            // broker, or a session grant that changed since the preflight).
            Err(_) if batch && !jobs::is_cancelled() => {
                return Ok(Outcome::Local("broker_refused"));
            }
            Err(_) if remote && !jobs::is_cancelled() => {
                return Ok(Outcome::Local("broker_unavailable"));
            }
            Err(error) => return Err(failed(error)),
        };
        match first {
            Reply::Upload => (),
            Reply::Local => return Ok(Outcome::Local("no_compatible_worker")),
            Reply::Failed(detail) if batch => return Err(batch_failed(detail)),
            Reply::DiskFull {
                required,
                available,
            } => return Err(CommandError::new(
                ErrorCode::InvalidState,
                format!(
                    "Cannot stage farm scene on home: need {required} bytes, {available} available"
                ),
            )
            .with_details(
                serde_json::json!({"reason":"insufficient_disk","worker":"home",
                "required_bytes":required,"available_bytes":available}),
            )
            .with_hint("Free disk space in the farm state directory and retry.")),
            _ => return Err(failed("invalid upload response")),
        }
        socket
            .set_read_timeout(Some(reply_deadline(remote, scene.len() as u64)))
            .map_err(failed)?;
        socket.set_write_timeout(Some(RENDER)).map_err(failed)?;
        let interrupt = socket.try_clone().map_err(failed)?;
        let cancel = jobs::cancel_check();
        let (guard, signal) = mpsc::channel::<()>();
        let pump = thread::spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                signal.recv_timeout(Duration::from_millis(20))
            {
                if cancel() {
                    transport::interrupt(&interrupt, Shutdown::Both);
                    jobs::render_cancel_if_ready();
                    break;
                }
            }
        });
        let result = (|| {
            broker_wait(|| std::io::copy(&mut &scene[..], &mut socket)).map_err(failed)?;
            if split {
                match broker_wait(|| read(&mut socket)).map_err(failed)? {
                    Reply::Local => return Ok(Outcome::Local("worker_unavailable")),
                    Reply::SplitStarted => {
                        lane.started()?;
                        write(&mut socket, &true).map_err(failed)?;
                    }
                    _ => return Err(failed("expected split authorization")),
                }
            }
            let mut delivered = 0;
            loop {
                if jobs::is_cancelled() {
                    return Err(failed("cancelled"));
                }
                match broker_wait(|| read(&mut socket)).map_err(failed)? {
                    Reply::Local if delivered == 0 => {
                        return Ok(Outcome::Local("worker_unavailable"));
                    }
                    Reply::Render { attempt, unit } => {
                        let start = Instant::now();
                        let started_us = super::timestamp_us();
                        let data = lane.render(unit)?;
                        let frame = Pixels {
                            started_us,
                            ended_us: super::timestamp_us(),
                            attempt,
                            unit,
                            bytes: data.len() as u64,
                            elapsed_ms: start.elapsed().as_millis() as u64,
                        };
                        write(&mut socket, &frame).map_err(failed)?;
                        broker_wait(|| socket.write_all(&data)).map_err(failed)?;
                    }
                    Reply::Verified {
                        unit,
                        bytes,
                        elapsed_ms,
                        done,
                    } if done == delivered + 1 && done <= total as u32 => {
                        let png =
                            broker_wait(|| body(&mut socket, bytes, MAX_IMAGE)).map_err(failed)?;
                        lane.verified(unit, &png, elapsed_ms)?;
                        delivered = done;
                    }
                    Reply::Complete(other, refusal) if delivered == total as u32 => {
                        if let Some(detail) = refusal {
                            return Ok(Outcome::HomeOnly(detail));
                        }
                        return Ok(other.map_or(Outcome::Complete, Outcome::Mixed));
                    }
                    Reply::Remote(receipt) if remote && delivered == total as u32 => {
                        return Ok(Outcome::Remote(receipt));
                    }
                    Reply::Failed(detail) if batch => return Err(batch_failed(detail)),
                    _ => return Err(failed("invalid local receipt")),
                }
            }
        })();
        drop(guard);
        let _ = pump.join();
        result
    }
}

#[test]
fn preflight_distinguishes_grant_broker_and_worker_state() {
    let root = tempfile::tempdir().unwrap();
    let client = Client {
        root: root.path().into(),
        session: "film".into(),
    };
    assert_eq!(client.ineligible("film"), Some("session_not_granted"));
    farm::grant(root.path(), "film").unwrap();
    assert_eq!(client.ineligible("film"), Some("broker_offline"));
    for (state, expected) in [
        ("offline", Some("worker_offline")),
        ("rendering", Some("worker_busy")),
        ("idle", None),
    ] {
        farm::publish(
            root.path(),
            &serde_json::json!({"role":"home","workers":[
                {"id":"home","state":"idle"},{"id":"remote","state":state}
            ]}),
        )
        .unwrap();
        assert_eq!(client.ineligible("film"), expected);
    }
}

#[test]
fn split_delivery_requires_a_ready_actor_and_observes_disconnect() {
    for ready in [true, false] {
        let (mut broker, mut actor) = transport::pair().unwrap();
        configure_delivery(&broker).unwrap();
        let waiter = thread::spawn(move || wait_for_home_range(&mut broker));
        assert!(matches!(read(&mut actor).unwrap(), Reply::SplitStarted));
        assert!(!waiter.is_finished());
        if ready {
            write(&mut actor, &true).unwrap();
        } else {
            drop(actor);
        }
        assert_eq!(waiter.join().unwrap().is_ok(), ready);
    }
}

#[test]
fn remote_tail_has_no_pixels_read_deadline_but_still_observes_eof() {
    let (mut broker, actor) = transport::pair().unwrap();
    broker.set_read_timeout(Some(INITIAL)).unwrap();
    configure_delivery(&broker).unwrap();
    assert_eq!(broker.read_timeout().unwrap(), None);
    drop(actor);
    assert!(read::<Pixels>(&mut broker).is_err());
}

#[test]
fn old_or_different_actors_cannot_authorize_an_upload() {
    use ba_farm::{
        Device,
        broker::Cohort,
        trust::{Role, Trust},
    };
    let dir = tempfile::tempdir().unwrap();
    let device = Device::Cpu;
    let actor = Actor {
        abi: [1; 32],
        profile: [2; 32],
    };
    let home = Home::new(
        Trust::open(dir.path(), Role::Home).unwrap(),
        dir.path().into(),
        vec![Cohort {
            abi: actor.abi,
            profile: actor.profile,
            device,
        }],
    )
    .unwrap();
    assert!(compatible(&home, Some(actor), device));
    for stale in [
        None,
        Some(Actor {
            abi: [3; 32],
            ..actor
        }),
        Some(Actor {
            profile: [4; 32],
            ..actor
        }),
    ] {
        assert!(!compatible(&home, stale, device));
    }
}

#[test]
fn remote_stills_wait_for_staging_plus_one_unit_and_shared_runs_do_not() {
    for bytes in [1, 1 << 30, ba_farm::MAX_SCENE as u64] {
        assert_eq!(reply_deadline(false, bytes), RENDER);
    }
    // A lease at the end of staging must still allow all three post-lease phases.
    let large = reply_deadline(true, 1 << 30);
    assert_eq!(large, RENDER * 3 + Duration::from_secs(120 + 1024));
    assert!(large - ba_farm::broker::remote_wait(1 << 30) > Duration::from_secs(15 + 3 * 600));
    // Bounded by the scene envelope.
    assert!(reply_deadline(true, ba_farm::MAX_SCENE as u64) < Duration::from_secs(24 * 3600));
}

#[test]
fn cancel_interrupts_even_the_longest_remote_wait() {
    let (mut actor, _broker) = transport::pair().unwrap();
    actor
        .set_read_timeout(Some(reply_deadline(true, ba_farm::MAX_SCENE as u64)))
        .unwrap();
    let interrupt = actor.try_clone().unwrap();
    let started = Instant::now();
    let reader = thread::spawn(move || read::<Reply>(&mut actor).is_err());
    thread::sleep(Duration::from_millis(50));
    transport::interrupt(&interrupt, Shutdown::Both);
    assert!(reader.join().unwrap());
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// A batch is refused with its reason before any scene byte is accepted; a shared run with
/// no worker keeps its old `Local` reply.
#[test]
fn a_batch_without_a_usable_worker_is_refused_before_upload() {
    use ba_farm::{
        Device, Product, Recipe,
        broker::Cohort,
        trust::{Role, Trust},
    };
    use ba_protocol::farm::Calibration;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    fs::create_dir_all(&root).unwrap();
    let generation = farm::grant(&root, "film").unwrap();
    let actor = Actor {
        abi: [1; 32],
        profile: [2; 32],
    };
    let home = Home::new(
        Trust::open(&dir.path().join("trust"), Role::Home).unwrap(),
        dir.path().join("runs"),
        vec![Cohort {
            abi: actor.abi,
            profile: actor.profile,
            device: Device::Cpu,
        }],
    )
    .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let spec = |placement| RunSpec {
        calibration: Calibration::Off,
        session: "film".into(),
        job: None,
        recipe: Recipe {
            product: Product::Sequence,
            device: Device::Cpu,
            width: 64,
            height: 64,
            percentage: 100,
            samples: 1,
        },
        frames: vec![1, 2, 3],
        chunk_size: 64,
        placement,
    };
    for (placement, actor, expected) in [
        (Placement::Batch, Some(actor), Some("worker_offline")),
        (Placement::Batch, None, Some("abi_mismatch")),
        (Placement::Shared, Some(actor), None),
    ] {
        let (broker, mut client) = transport::pair().unwrap();
        let open = Open::Start {
            actor,
            spec: spec(placement),
            generation,
            bytes: 4096,
        };
        write(&mut client, &open).unwrap();
        session(broker, &root, &home, rt.handle()).unwrap();
        match (read::<Reply>(&mut client).unwrap(), expected) {
            (Reply::Failed(detail), Some(reason)) => assert_eq!(detail["reason"], reason),
            (Reply::Local, None) => {}
            _ => panic!("unexpected reply for {placement:?}"),
        }
        // The broker closed without asking for the scene.
        assert!(read::<Reply>(&mut client).is_err());
    }
    assert!(home.snapshot()["jobs"].as_array().unwrap().is_empty());
}

#[test]
fn a_stopped_batch_names_its_reason_progress_and_fix() {
    let error = batch_failed(serde_json::json!({
        "reason": "worker_offline", "worker": "ab", "verified": 3, "total": 70
    }));
    assert_eq!(error.code, ErrorCode::InvalidState);
    assert!(
        error.message.contains("worker_offline"),
        "{}",
        error.message
    );
    assert!(error.message.contains("3 of 70"), "{}", error.message);
    assert!(
        error
            .message
            .contains("nothing was rendered or published here")
    );
    assert!(error.fix_hint.unwrap().contains("ba worker join"));
    assert_eq!(error.details.unwrap()["worker"], "ab");
}
