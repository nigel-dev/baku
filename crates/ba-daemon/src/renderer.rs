//! Local, disposable GPU lanes. Affinity is the author's private socket;
//! the machine-wide Permit bounds the number of warm replicas and retires
//! the LRU one when another document needs a lane. No public worker server.
use ba_commands::{
    HandlerRegistry, SessionState,
    handlers::{config, gpu, jobs, render},
    render_executor::{Operation, Outcome, RenderExecutor, Scene, Task},
};
use ba_protocol::{
    BaConfig, CommandError, ErrorBody, ErrorCode, ProgressEvent, read_frame, write_frame,
};
use ba_spec::SpecRegistry;
use blender_sys::BlenderEngine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    process::{Child, Command, Stdio},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use ba_protocol::transport::Stream;
mod output;
mod parent;
mod stall;
#[cfg(feature = "test-hooks")]
pub use stall::Watch as RenderWatch;
mod worker_log;
use output::Output;
use stall::{Clock, Watch};
#[cfg(test)]
mod tests;
const CANCEL_POLL_MS: i32 = 20;
const IDLE_POLL_MS: i32 = 100;
const REAP_GRACE: Duration = Duration::from_secs(4);
const REAP_POLL: Duration = Duration::from_millis(5);

#[derive(Clone, Serialize, Deserialize)]
struct Owner {
    session: String,
    lock: std::path::PathBuf,
    idle: Option<Duration>,
}

#[cfg(unix)]
use std::io;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use windows::readable;

#[derive(Serialize, Deserialize)]
enum Request {
    Start(Owner, String),
    Reserve,
    Device(String),
    Execute(Box<Task>, BTreeMap<String, Value>),
    Idle,
}
#[derive(Serialize, Deserialize)]
enum Message {
    Heartbeat,
    Ready(Value),
    Status(Value),
    Progress(ProgressEvent, Option<Value>),
    /// Authoritative cache misses, replaced before a retry. Private wire;
    /// this can be sparse even when the public request has unit stride.
    FramePlan(Vec<i32>),
    NeedBase,
    Done(Value, Value),
    Rejected(ErrorBody, Value),
    Failed(ErrorBody),
}
fn failure(e: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::BlenderError, format!("GPU render worker: {e}"))
        .with_hint("The authoring scene is intact. Retry the render to start a fresh worker.")
}
fn remote(e: ErrorBody) -> CommandError {
    CommandError {
        code: e.code,
        message: e.message,
        details: e.details,
        fix_hint: e.fix_hint,
    }
}
#[cfg(unix)]
fn readable(s: &Stream, ms: i32) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: s.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the stream outlives poll and the array has one element.
    let n = unsafe { libc::poll(&mut fd, 1, ms) };
    if n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
        return Err(io::Error::last_os_error());
    }
    Ok(n > 0)
}

struct Lane {
    child: Child,
    socket: Stream,
    #[cfg(windows)]
    _job: windows::Job,
    timeout: Duration,
    clock: Clock,
    /// Where this renderer's stderr goes ([`worker_log`]).
    log: Option<worker_log::Destination>,
}
impl Lane {
    fn start(logs: &Logs) -> Result<Self, CommandError> {
        let mut cmd = Command::new(std::env::current_exe().map_err(failure)?);
        cmd.env("BAKU_CONFIG", config::config_path());
        cmd.arg("--render-worker")
            .env_remove("BAKU_TOKEN")
            .env_remove("BAKU_REQUIRE_CHECKPOINT")
            .stdout(Stdio::null());
        Self::spawn(cmd, Some(logs))
    }
    /// Spawn a renderer; with `logs` its stderr goes to a log of its own.
    fn spawn(mut cmd: Command, logs: Option<&Logs>) -> Result<Self, CommandError> {
        if logs.is_some() {
            cmd.stderr(Stdio::piped());
        }
        #[cfg(target_os = "linux")]
        {
            let parent = std::process::id();
            // SAFETY: the post-fork closure only makes async-signal-safe system calls.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::getppid() as u32 != parent {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(unix)]
        let (mut child, socket) = {
            let (socket, peer) = ba_protocol::transport::pair().map_err(failure)?;
            let child = cmd
                .stdin(Stdio::from(OwnedFd::from(peer)))
                .spawn()
                .map_err(failure)?;
            (child, socket)
        };
        #[cfg(windows)]
        let (mut child, socket, job) = windows::spawn(&mut cmd).map_err(failure)?;
        let log = logs.and_then(|logs| {
            let pipe = child.stderr.take()?;
            Some(worker_log::capture(
                pipe,
                &logs.dir,
                &logs.session,
                child.id(),
            ))
        });
        Ok(Self {
            child,
            socket,
            #[cfg(windows)]
            _job: job,
            timeout: ba_protocol::silence_limit(),
            clock: Clock::wall(),
            log,
        })
    }
    /// The next answer. Heartbeats prove the process lives; with `watch` (a render) written
    /// frames must also keep coming, or the render is stalled and the renderer is stopped.
    fn receive(&mut self, mut watch: Option<&mut Watch>) -> Result<Message, CommandError> {
        let mut admission = gpu::RendererWait::default();
        let mut activity = Instant::now();
        loop {
            if jobs::is_cancelled() {
                self.terminate();
                return Err(CommandError::new(
                    ErrorCode::JobCancelled,
                    "GPU render cancelled",
                ));
            }
            // The script owns its per-call timeout_ms; that clock excludes
            // renders and GPU waits. The frame and transport watchdogs below run independently.
            if ba_commands::handlers::script::budget_expired() {
                self.terminate();
                return Err(CommandError::new(
                    ErrorCode::Timeout,
                    "script.run exhausted its budget during GPU rendering",
                ));
            }
            if let Some(watch) = watch.as_deref()
                && watch.expired(self.clock.now())
            {
                let error = watch.stalled(self.clock.now(), self.child.id(), self.log.as_ref());
                crate::actor::log(&error.message);
                self.terminate();
                return Err(error);
            }
            if !readable(&self.socket, CANCEL_POLL_MS).map_err(failure)? {
                if activity.elapsed() < self.timeout {
                    continue;
                }
                self.terminate();
                let mut error =
                    CommandError::new(ErrorCode::Timeout, "GPU renderer stopped responding");
                if let Some(frame) = watch.as_deref().and_then(Watch::frame) {
                    error.message.push_str(&format!(" on frame {frame}"));
                    error = error.with_details(json!({"frame":frame}));
                }
                return Err(error);
            }
            let msg = read_frame(&mut self.socket)
                .map_err(failure)?
                .ok_or_else(|| failure("process exited before replying"))?;
            activity = Instant::now();
            match msg {
                Message::Heartbeat => self.clock.beat(),
                Message::Status(status) => gpu::renderer_state(status, Some(self.child.id())),
                Message::FramePlan(frames) => {
                    if let Some(watch) = watch.as_deref_mut() {
                        watch.plan(frames);
                    }
                }
                Message::Progress(e, queue) => {
                    if let Some(watch) = watch.as_deref_mut() {
                        watch.progress(
                            self.clock.now(),
                            &e,
                            queue.is_some() || e.stage == gpu::KERNEL_COMPILE,
                        );
                    }
                    admission.progress(&e.stage, queue);
                    if let Some(scope) = jobs::current_scope() {
                        if e.stage == "render" || e.stage == render::CACHE_HIT_STAGE {
                            scope.record_frame_stage(
                                e.frame,
                                e.frames_done,
                                e.total_frames,
                                e.progress,
                                &e.stage,
                            )
                        } else {
                            scope.record_progress(
                                e.frames_done,
                                e.total_frames,
                                e.progress,
                                &e.stage,
                            )
                        }
                    }
                }
                other => return Ok(other),
            }
        }
    }
    fn terminate(&mut self) {
        if let Err(e) = self.child.kill()
            && !matches!(self.child.try_wait(), Ok(Some(_)))
        {
            crate::actor::log(&format!("terminate renderer: {e}"));
        }
        if let Err(e) = self.child.wait() {
            crate::actor::log(&format!("reap renderer: {e}"))
        }
    }
    fn call(
        &mut self,
        req: Request,
        mut watch: Option<&mut Watch>,
    ) -> Result<Message, CommandError> {
        if let Some(watch) = watch.as_deref_mut() {
            watch.begin(self.clock.now());
        }
        write_frame(&mut self.socket, &req).map_err(failure)?;
        if let Request::Execute(task, _) = &req
            && let Scene::Patch(delta) = &task.scene
        {
            delta.write_buffers(&mut self.socket).map_err(failure)?;
        }
        self.receive(watch)
    }
}
fn shutdown(s: &Stream, how: std::net::Shutdown) {
    if let Err(e) = s.shutdown(how)
        && e.kind() != std::io::ErrorKind::NotConnected
    {
        crate::actor::log(&format!("renderer shutdown: {e}"))
    }
}
impl Drop for Lane {
    fn drop(&mut self) {
        shutdown(&self.socket, std::net::Shutdown::Both);
        let deadline = Instant::now() + REAP_GRACE;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(REAP_POLL),
                Err(e) => {
                    crate::actor::log(&format!("renderer exit check: {e}"));
                    break;
                }
                _ => break,
            }
        }
        self.terminate()
    }
}

/// Where renderers' stderr logs go: the session's log directory.
struct Logs {
    dir: std::path::PathBuf,
    session: String,
}

pub struct Local {
    owner: Owner,
    lane: Option<Lane>,
    cycles: String,
    working: bool,
    /// The identity the last renderer that ran a task reported; kept when its lane retires.
    identity: Option<Value>,
    logs: Logs,
}

impl Local {
    pub fn new(opts: &crate::ServerOptions) -> Self {
        Self {
            owner: Owner {
                session: opts.session_id.clone(),
                lock: ba_supervisor::life_lock_path(&opts.runtime_root, &opts.session_id),
                idle: opts.idle_shutdown,
            },
            lane: None,
            cycles: String::new(),
            working: false,
            identity: None,
            logs: Logs {
                dir: ba_supervisor::logs_dir(&opts.runtime_root),
                session: opts.session_id.clone(),
            },
        }
    }
    fn retire(&mut self) {
        self.lane = None;
        self.working = false;
        gpu::renderer_state(
            json!({"enabled":true,"backend":"lazy","cycles_device":self.cycles}),
            None,
        );
    }
    fn broken(&mut self, why: &str) -> CommandError {
        self.retire();
        failure(why)
    }
    fn send(
        &mut self,
        request: Request,
        watch: Option<&mut Watch>,
    ) -> Result<Message, CommandError> {
        let Some(lane) = self.lane.as_mut() else {
            return Err(failure("lane not reserved"));
        };
        match lane.call(request, watch) {
            // An answered error is not a broken connection.
            Ok(Message::Failed(e)) => Err(remote(e)),
            Ok(msg) => Ok(msg),
            Err(e) => {
                self.retire();
                Err(e)
            }
        }
    }
    fn status(&self, state: Value) {
        gpu::renderer_state(state, self.lane.as_ref().map(|l| l.child.id()))
    }
}

impl RenderExecutor for Local {
    fn reserve(&mut self, config: &BaConfig) -> Result<bool, CommandError> {
        self.cycles = config.cycles_device.clone();
        if !self.working {
            self.tick()
        }
        if let Some(lane) = &mut self.lane {
            // Idle eviction can race the handshake. No render has been
            // submitted; only a lost reservation may reconnect.
            match lane.call(Request::Reserve, None) {
                Ok(Message::Ready(status)) => {
                    self.working = true;
                    self.status(status);
                    return Ok(true);
                }
                Ok(Message::Failed(err)) => return Err(remote(err)),
                Ok(_) => return Err(self.broken("unexpected reservation reply")),
                Err(e) if matches!(e.code, ErrorCode::JobCancelled | ErrorCode::Timeout) => {
                    self.retire();
                    return Err(e);
                }
                Err(_) => self.retire(),
            }
        }
        let mut lane = Lane::start(&self.logs)?;
        match lane.call(
            Request::Start(self.owner.clone(), config.cycles_device.clone()),
            None,
        )? {
            Message::Ready(status) => {
                self.lane = Some(lane);
                self.working = true;
                self.status(status);
                Ok(false)
            }
            Message::Failed(err) => {
                if err.code == ErrorCode::InvalidState {
                    gpu::renderer_state(
                        json!({"enabled":false,"backend":"NONE","cycles_device":"CPU","reason":err.message}),
                        None,
                    );
                }
                Err(remote(err))
            }
            _ => Err(failure("unexpected renderer greeting")),
        }
    }
    fn configure(&mut self, device: &str) -> Result<(), CommandError> {
        // Configuration never leases a renderer. Validate on the running
        // device if there is one, otherwise resolve the preference at boot.
        self.tick();
        if self.lane.is_none() {
            if !matches!(device, "AUTO" | "CPU") {
                return Err(CommandError::new(ErrorCode::InvalidState,format!("No running renderer to verify Cycles backend '{device}'"))
                    .with_hint("Warm it with session.ping init_gpu:true first, or use apply_engine:false without persist to store only a session preference."));
            }
            self.cycles = device.to_owned();
            gpu::renderer_state(
                json!({"enabled":true,"backend":"lazy","cycles_device":device}),
                None,
            );
            return Ok(());
        }
        self.working = true;
        match self.send(Request::Device(device.into()), None)? {
            Message::Ready(status) => {
                self.status(status);
                self.cycles = device.into();
                Ok(())
            }
            _ => Err(self.broken("unexpected device reply")),
        }
    }
    fn execute(&mut self, task: Task) -> Result<Outcome, CommandError> {
        let mut watch = matches!(
            task.op,
            Operation::Frame | Operation::Preview | Operation::Sequence | Operation::Sheet
        )
        .then(|| {
            Watch::new(
                Duration::from_secs(task.config.render_stall_secs),
                task.frames,
            )
        });
        #[cfg(feature = "farm")]
        let publishing = task.config.farm && matches!(task.op, Operation::Sequence);
        let result = self.send(
            Request::Execute(Box::new(task), config::session_overrides()),
            watch.as_mut(),
        );
        // send retires and reaps a broken child before returning. Finish
        // its transaction before the caller observes failure/cancellation.
        #[cfg(feature = "farm")]
        if publishing && result.is_err() && self.lane.is_none() {
            ba_supervisor::farm::publication::recover(&ba_protocol::platform::runtime_dir())
                .map_err(|e| failure(format!("recovering farm publication: {e}")))?;
        }
        match result? {
            Message::Done(value, status) => {
                self.identity = Some(status["identity"].clone());
                self.status(status);
                Ok(Outcome::Rendered(value))
            }
            Message::Rejected(e, status) => {
                self.status(status);
                Ok(Outcome::Rejected(remote(e)))
            }
            Message::NeedBase => Ok(Outcome::NeedBase),
            _ => Err(self.broken("unexpected render reply")),
        }
    }
    fn identity(&self) -> Option<Value> {
        self.identity.clone()
    }
    fn tick(&mut self) {
        let Some(lane) = self.lane.as_mut() else {
            return;
        };
        if std::mem::take(&mut self.working)
            && write_frame(&mut lane.socket, &Request::Idle).is_err()
        {
            return self.retire();
        }
        if !matches!(lane.child.try_wait(), Ok(None)) {
            return self.retire();
        }
        loop {
            match readable(&lane.socket, 0) {
                Ok(false) => break,
                Err(e) => {
                    crate::actor::log(&format!("renderer poll: {e}"));
                    return self.retire();
                }
                Ok(true) => match read_frame(&mut lane.socket) {
                    Ok(Some(Message::Status(state))) => {
                        gpu::renderer_state(state, Some(lane.child.id()))
                    }
                    _ => return self.retire(),
                },
            }
        }
    }
}

struct Replica {
    engine: BlenderEngine,
    commands: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    config: BaConfig,
    revision: Option<u64>,
    changed: Option<usize>,
    render_data: Option<ba_supervisor::gpu_slot::IdleHolder>,
    pressure_read: Instant,
    /// [`render::renderer_identity`], refreshed when the Cycles device changes; an error is
    /// carried as {"error"} so a recipe refuses to key on it.
    identity: Value,
}
fn identity_of(engine: &BlenderEngine) -> Value {
    render::renderer_identity(engine).unwrap_or_else(|error| {
        crate::actor::log(&format!("renderer identity: {error}"));
        json!({ "error": error })
    })
}
impl Replica {
    fn status(&self) -> Value {
        let mut info = gpu::state(true, false);
        info["identity"] = self.identity.clone();
        if let Some(revision) = self.revision {
            info["mirror"] = json!({"revision":revision,"changed_ids":self.changed});
        }
        info
    }

    /// Give back the GPU render data earlier renders left (the next render here rebuilds it) when
    /// a render elsewhere waits for VRAM it would free: only after the author sends Idle (so
    /// also between renders in a script), only by the renderer idle longest,
    /// and with no time limit of its own. Without pressure nothing is given back, so renders that
    /// come back to back keep their data.
    fn release_under_pressure(&mut self, idle: Duration) {
        #[cfg(feature = "farm")]
        if idle >= ba_commands::render_export::STILL_SEAL_TTL {
            self.disarm_still();
        }
        if !gpu::holds_render_data() {
            self.render_data = None;
            return;
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let last_work_ms = now_ms.saturating_sub(idle.as_millis() as u64);
        match &self.render_data {
            Some(holder) => holder.set_last_work(last_work_ms),
            None => {
                let prefix = ba_supervisor::gpu_slot_prefix(&self.config);
                match ba_supervisor::gpu_slot::IdleHolder::register(&prefix, last_work_ms) {
                    Ok(holder) => self.render_data = Some(holder),
                    Err(error) => {
                        crate::actor::log(&format!(
                            "cannot register as keeping GPU render data: {error}"
                        ));
                        return;
                    }
                }
            }
        }
        if self.pressure_read.elapsed() < ba_supervisor::gpu_slot::VRAM_POLL {
            return;
        }
        self.pressure_read = Instant::now();
        let Some(missing) = gpu::vram_pressure(&self.config) else {
            return;
        };
        let longest = self.render_data.as_ref().is_some_and(|holder| {
            holder.longest_idle().unwrap_or_else(|e| {
                crate::actor::log(&format!("inspect idle renderers: {e}"));
                false
            })
        });
        if !longest {
            return;
        }
        let before = gpu::process_vram_mib();
        let started = Instant::now();
        match self.engine.gpu_release() {
            Ok(()) => {
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                let freed = before
                    .zip(gpu::process_vram_mib())
                    .map(|(before, after)| before.saturating_sub(after));
                gpu::note_release(freed, ms, missing);
                self.render_data = None;
                self.disarm_still();
                crate::actor::log(&format!(
                    "released GPU render data: a render elsewhere waits for {missing} MiB of VRAM; freed {} MiB in {ms:.0} ms (the next render here rebuilds it)",
                    freed.map_or_else(|| "unmeasured".to_string(), |mib| mib.to_string()),
                ));
            }
            Err(error) => crate::actor::log(&format!("could not release GPU render data: {error}")),
        }
    }

    fn set_device(&mut self, device: &str) -> Result<(), CommandError> {
        render::activate_cycles_device(&self.engine,device).map_err(|e|{
            CommandError::new(ErrorCode::BlenderError,format!("Cycles device '{device}' was rejected: {}",e.message))
                .with_hint("Use AUTO or CPU, or apply_engine: false to store the preference without activating it.")
        })?;
        self.config.cycles_device = device.to_owned();
        self.identity = identity_of(&self.engine);
        Ok(())
    }

    /// Run one dispatched task. The author's scene trust is applied for the render it belongs to
    /// and dropped immediately after: a warm lane is reused for another document, and a scene's
    /// Freestyle style scripts must never inherit the previous one's permission.
    fn render(&mut self, task: Task) -> Result<Message, CommandError> {
        let op = task.op;
        let trusted = task.freestyle_scripts_trusted && !matches!(op, Operation::Preview);
        let render_op = !matches!(op, Operation::Bake | Operation::BakeImage);
        let result = if !render_op {
            // A bake renders no Freestyle strokes and runs no style module.
            self.render_lane(task)
        } else {
            self.state.freestyle_scripts_trusted = trusted;
            self.engine.freestyle_set_allow_scripts(trusted);
            let result = self.render_lane(task);
            self.engine.freestyle_set_allow_scripts(false);
            self.state.freestyle_scripts_trusted = false;
            result
        };
        match result {
            // A style module that failed inside the worker's engine fails the task even when the
            // handler reported a result: the author never receives a value for a render whose
            // styles did not run. Only a render that reached its handler is checked (a bake runs
            // no style module, and a NeedBase reply rendered nothing).
            Ok(Message::Done(value, status)) if render_op => {
                match ba_commands::freestyle_script_error() {
                    None => Ok(Message::Done(value, status)),
                    Some(message) => {
                        self.revision = None;
                        self.disarm_still();
                        Err(CommandError::new(ErrorCode::BlenderError, message)
                            .with_hint(
                                "Port custom Freestyle style modules to Psychoscript (JavaScript) using `import { Operators, ... } from \"freestyle\"`, or switch Freestyle control mode to EDITOR.",
                            )
                            .with_details(json!({"freestyle_script_error": true})))
                    }
                }
            }
            other => {
                if !matches!(other, Ok(Message::Done(..))) {
                    self.disarm_still();
                }
                other
            }
        }
    }

    fn render_lane(&mut self, task: Task) -> Result<Message, CommandError> {
        #[cfg(feature = "farm")]
        if task.config.farm
            && let Some(session) = gpu::owner_session()
        {
            crate::farm::install(&ba_protocol::platform::runtime_dir(), session);
        }
        // Taking the exact-copy cache leaves it disabled: every early return and error below
        // (a bake, a refused base, a failed load) clears it.
        #[cfg(feature = "farm")]
        let mut still = std::mem::take(
            self.state
                .still_seal
                .get_mut()
                .unwrap_or_else(|e| e.into_inner()),
        );
        #[cfg(feature = "farm")]
        let prior = self.revision;
        #[cfg(feature = "farm")]
        let same_scratch = self.state.scratch_dir == task.scratch;
        self.state.scratch_dir = task.scratch;
        let dir = self.state.scratch_dir.clone();
        let (rev, changes) = match task.scene {
            Scene::Exact { revision, digest } => {
                self.revision = None;
                self.engine
                    .file_open_copy(dir.join(".render.blend"))
                    .map_err(failure)?;
                // Validate what Blender actually loaded before accepting a
                // base. Warm revisions read only the changed IDs.
                let loaded = self
                    .engine
                    .file_save_exact_bytes(dir.join(".render.blend"))
                    .map_err(failure)?;
                let got = ba_commands::blend_digest::worker_digest(&loaded).map_err(failure)?;
                if got != digest {
                    // Only pay for the per-ID comparison on a real refusal.
                    let difference = std::fs::read(dir.join(".render.blend"))
                        .map_err(|err| err.to_string())
                        .and_then(|base| {
                            ba_commands::blend_digest::first_render_difference(&base, &loaded)
                        });
                    return Err(reload_mismatch(digest, got, difference));
                }
                self.state.shot_tiles = Default::default();
                ba_commands::render_bake::restore_worker(&dir.join(".render-pixels"))?;
                (revision, None)
            }
            Scene::Patch(mut delta) => {
                if !delta.apply(&self.engine, self.revision.take()) {
                    return Ok(Message::NeedBase);
                }
                (delta.revision, Some(delta.count()))
            }
        };
        self.revision = Some(rev);
        self.changed = changes;
        if self.config.cycles_device != task.config.cycles_device {
            self.set_device(&task.config.cycles_device)?;
        }
        self.config = task.config;
        // Arm only for a frame, after the checked exact load or applied patch, before dispatch.
        // The cached copy survives only an applied empty patch from the same prior revision.
        #[cfg(feature = "farm")]
        {
            still.arm_task(&ba_commands::render_export::Arming {
                frame: matches!(task.op, Operation::Frame),
                trusted: self.state.freestyle_scripts_trusted,
                config: &self.config,
                scratch: &self.state.scratch_dir,
                same_scratch,
                prior,
                revision: rev,
                changes,
            });
            *self
                .state
                .still_seal
                .get_mut()
                .unwrap_or_else(|e| e.into_inner()) = still;
        }
        let cmd = match task.op {
            Operation::Preview => None,
            Operation::Frame => Some("render.frame"),
            Operation::Sequence => Some("render.sequence"),
            Operation::Sheet => Some("render.contact_sheet"),
            Operation::Bake | Operation::BakeImage => {
                self.revision = None;
                let op = if matches!(task.op, Operation::Bake) {
                    "object.bake"
                } else {
                    "object.bake_image"
                };
                let raw = gpu::run_command(gpu::settings(&self.config, true), || {
                    gpu::acquire()?;
                    ba_commands::render_bake::execute_worker(
                        &self.engine,
                        op,
                        &task.params["args"],
                        &task.params["overrides"],
                        &dir.join(".baked-pixels"),
                    )
                })?;
                return Ok(Message::Done(raw, self.status()));
            }
        };
        // Only this closed operation set can reach the engine. The worker
        // itself takes the fair render slot and measures its actual VRAM.
        let guard = ba_commands::mirror::RenderState::capture(&self.engine);
        let result = if let Some(cmd) = cmd {
            self.commands.dispatch(
                cmd,
                &task.params,
                &self.engine,
                &mut self.state,
                &mut self.config,
                &self.specs,
            )
        } else {
            // Keep previews inside the same revision fence, even on error.
            let samples = task.params["samples"]
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .unwrap_or_default();
            render::watch_preview_options(&self.engine, &self.config, samples, &task.params).map(
                |png| {
                    json!({
                        "png":base64::Engine::encode(&base64::engine::general_purpose::STANDARD,png)
                    })
                },
            )
        };
        if guard != ba_commands::mirror::RenderState::capture(&self.engine) {
            // A handler failed to put back a render override. The pixels
            // already produced cannot be retried; fence the next revision.
            self.revision = None;
            self.disarm_still();
            crate::actor::log("render settings changed during rendering; requiring a fresh base");
        }
        match result {
            Ok(value) => Ok(Message::Done(value, self.status())),
            Err(e) if e.code == ErrorCode::ValidationError => {
                Ok(Message::Rejected(e.to_body(), self.status()))
            }
            Err(e) => {
                self.revision = None;
                self.disarm_still();
                Err(e)
            }
        }
    }

    /// Clear the renderer-armed exact-copy cache (failure, guard mismatch, nonframe, pressure).
    fn disarm_still(&mut self) {
        #[cfg(feature = "farm")]
        self.state
            .still_seal
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .disarm();
    }
}

fn reload_mismatch(
    expected: u64,
    actual: u64,
    difference: Result<Option<ba_commands::blend_digest::RenderDifference>, String>,
) -> CommandError {
    let (why, first) = match difference {
        Ok(Some(diff)) => (
            format!(
                "{} '{}' {} at {} (block {})",
                diff.kind, diff.name, diff.change, diff.section, diff.block
            ),
            json!(diff),
        ),
        Ok(None) => (
            "datablock order or staged copy changed".into(),
            json!({"section":"datablock order"}),
        ),
        Err(err) => (
            format!("could not compare .render.blend: {err}"),
            json!({"section":".render.blend","error":err}),
        ),
    };
    CommandError::new(ErrorCode::InvalidState, format!("render base differs after load: {why}; expected {expected:016x}, got {actual:016x}"))
        .with_details(json!({"reason":"reload_digest_mismatch","first_difference":first,"expected":format!("{expected:016x}"),"actual":format!("{actual:016x}")}))
        .with_hint("Inspect details.first_difference and run scene.validate. Check the named datablock after save/reopen; ba search 'render base differs' explains the replica check.")
}

fn admission_error(message: String) -> CommandError {
    if let Some(reason) = message.strip_prefix("SESSION_CAPACITY:") {
        CommandError::new(ErrorCode::SessionCapacity, reason.trim())
            .with_details(json!({"retryable":true}))
    } else {
        CommandError::new(ErrorCode::InternalError, message)
    }
}

fn inherited() -> Result<Stream, String> {
    #[cfg(windows)]
    let input = windows::inherited().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    let input = Stream::from(
        std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| e.to_string())?,
    );
    Ok(input)
}
pub fn serve() -> Result<(), String> {
    crate::install_build_identity();
    let mut input = inherited()?;
    // No listener or user-facing command mode: the parent must own the inherited
    // duplex socket and reserve a lane before Blender is initialized.
    let Some(Request::Start(owner, device)) = read_frame(&mut input).map_err(|e| e.to_string())?
    else {
        return Err("missing renderer reservation".into());
    };
    let watcher = parent::watch(&input).map_err(|e| e.to_string())?;
    let (output, _writer) = Output::start(
        &input,
        watcher.cancel_flag(),
        ba_protocol::KEEPALIVE_INTERVAL,
    )?;
    let (mut cfg, _) = config::live_start(Default::default());
    cfg.cycles_device = device;
    gpu::remember_session(owner.session, owner.lock);
    let startup = (|| {
        let permit = ba_supervisor::Permit::acquire_with_prefix(
            cfg.max_gpu_sessions,
            &ba_supervisor::gpu_slot_prefix(&cfg),
        )
        .map_err(admission_error)?;
        if watcher.lost() {
            return Err(failure("author exited during admission"));
        }
        let engine = BlenderEngine::init_default(true).map_err(|e| failure(e.message))?;
        if !engine.gpu_enabled() {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "No GPU backend could be initialised; the scene is still available on CPU",
            ));
        }
        if !matches!(cfg.cycles_device.as_str(), "AUTO" | "CPU") {
            render::activate_cycles_device(&engine,&cfg.cycles_device).map_err(|err|
                CommandError::new(ErrorCode::BlenderError,format!("Cycles device '{}' was rejected: {}",cfg.cycles_device,err.message))
                .with_hint("Set cycles_device to AUTO or CPU, or choose a backend supported on this machine."))?;
            engine
                .cycles_warm_kernels()
                .map_err(|e| failure(e.message))?;
        } else {
            render::init_cycles_device(&engine, &cfg);
        }
        let info = engine.gpu_info_json().map_err(|e| failure(e.message))?;
        gpu::remember_info(&serde_json::from_str(&info).map_err(failure)?);
        Ok((permit, engine))
    })();
    let (permit, engine) = match startup {
        Ok(ok) => ok,
        Err(err) => {
            return output.send(Message::Failed(err.to_body()));
        }
    };
    let mut replica = Replica {
        identity: identity_of(&engine),
        engine,
        config: cfg,
        commands: HandlerRegistry::new(),
        specs: SpecRegistry::load_all(),
        state: {
            // The lane's own scene is nobody's: each task carries its author's trust bit and it
            // is applied for that render alone.
            let mut state = SessionState::new("render");
            state.freestyle_scripts_trusted = false;
            state
        },
        revision: None,
        changed: None,
        render_data: None,
        pressure_read: Instant::now(),
    };
    // Enable the orphan watcher's in-frame cancellation only during the
    // lifetime of this engine.
    struct Ready;
    impl Drop for Ready {
        fn drop(&mut self) {
            jobs::set_engine_ready(false)
        }
    }
    jobs::set_engine_ready(true);
    let _ready = Ready;
    output.send(Message::Ready(gpu::state(true, false)))?;
    let mut last = Instant::now();
    let mut working = true;
    let mut advertised = false;
    let mut last_status = replica.status();
    loop {
        if watcher.lost() {
            break;
        }
        if !readable(&input, IDLE_POLL_MS).map_err(|e| e.to_string())? {
            if !working {
                // Do not churn durable LRU records for every frame of
                // a warm preview burst. Only an idle lane is a victim.
                if !advertised {
                    permit.idle(true);
                    advertised = true
                }
                let idle = owner
                    .idle
                    .unwrap_or_else(|| Duration::from_secs(replica.config.idle_shutdown_secs));
                if permit.requested() || (!idle.is_zero() && last.elapsed() >= idle) {
                    break;
                }
                replica.release_under_pressure(last.elapsed());
                // No periodic writes: an author doing CPU work cannot drain
                // this socket. Only a pressure release or kernel transition
                // can change the idle state.
                let kernels = blender_sys::cycles_kernels_state();
                if (last_status["cycles_kernels"].as_str().unwrap_or("none") != kernels)
                    || (replica.render_data.is_none()
                        && last_status["released"] != gpu::last_release())
                {
                    last_status = replica.status();
                    output.send(Message::Status(last_status.clone()))?;
                }
            }
            continue;
        }
        let Some(mut request) = read_frame::<_, Request>(&mut input).map_err(|e| e.to_string())?
        else {
            break;
        };
        if matches!(request, Request::Idle) {
            last = Instant::now();
            working = false;
            if permit.contended() {
                permit.idle(true);
                advertised = true;
            }
            continue;
        }
        if advertised {
            // An already queued producer wins over a new burst from
            // this lane. The parent can reconnect before it sends work.
            if permit.requested() {
                break;
            }
            permit.idle(false);
            advertised = false;
        }
        working = true;
        output.working()?;
        if let Request::Execute(task, _) = &mut request
            && let Scene::Patch(delta) = &mut task.scene
        {
            delta.read_buffers(&mut input).map_err(|e| e.to_string())?;
        }
        let result = match request {
            Request::Start(..) | Request::Idle => return Err("unexpected renderer request".into()),
            Request::Device(device) => replica
                .set_device(&device)
                .map(|_| Message::Ready(replica.status())),
            Request::Reserve => Ok(Message::Ready(replica.status())),
            Request::Execute(task, overrides) => (|| {
                // Admission refreshes the file while queued. Preserve the
                // author's non-persisted settings above those live values,
                // including removal of an override after a persisted write.
                if overrides != config::session_overrides() {
                    config::restore_session_overrides(overrides)
                        .map_err(|e| CommandError::new(ErrorCode::ValidationError, e))?;
                }
                let sender = output.clone();
                let cancelled = watcher.cancel_flag();
                let schedule = output.clone();
                let disconnected = watcher.cancel_flag();
                #[cfg(feature = "farm")]
                let job = task.farm_job.as_deref().unwrap_or("render");
                #[cfg(not(feature = "farm"))]
                let job = "render";
                let scope = jobs::JobScope::new(job, watcher.cancel_flag(), move |e| {
                    if sender.send(Message::Progress(e, gpu::waiting())).is_err() {
                        cancelled.store(true, Ordering::SeqCst)
                    }
                })
                .with_frame_plan(move |pending| {
                    if schedule.send(Message::FramePlan(pending.to_vec())).is_err() {
                        disconnected.store(true, Ordering::SeqCst)
                    }
                });
                jobs::with_job_scope(Arc::new(scope), || replica.render(*task))
            })(),
        };
        let reply = result.unwrap_or_else(|e| Message::Failed(e.to_body()));
        if let Message::Done(_, state) | Message::Rejected(_, state) | Message::Ready(state) =
            &reply
        {
            last_status = state.clone()
        }
        if watcher.lost() {
            break;
        }
        output.send(reply)?;
    }
    Ok(())
}
