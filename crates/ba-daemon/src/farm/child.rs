//! Restricted render-child bootstrap for a single sealed scene.
//!
//! Each child verifies the OS boundary, reads a typed task from the
//! inherited pipe, opens the fixed sealed scene, and
//! calls the farm render primitive directly. It never dispatches a Baku
//! command, builds a request, reads a path/settings/parameter from the wire, or
//! starts another process. The parent owns admission, transfer and cancellation.
//!
//! Every unit writes the same fixed output basename in a private job
//! directory. Metal retains its factory probe process for more units of one
//! offer. A Windows GPU child started with `--reply` keeps its first sealed
//! unit's scene and recipe for more units of that offer (or of a later,
//! byte-identical standard sequence offer on the same connection), each in
//! a fresh scratch directory; its factory probe stays single use. Any failed proof,
//! malformed task, unsupported scene,
//! wrong backend or oversized frame is an error; the parent discards the
//! scratch.

use anyhow::{Context, Result, anyhow, bail};
use ba_commands::blend_digest;
use ba_commands::handlers::render::{
    activate_cycles_device, enabled_cycles_devices, render_farm_unit, retry_cold_metal,
};
use ba_commands::render_export::fluids::Bundle;
use ba_commands::shots::MAX_FRAME;
use ba_protocol::farm::{Device, Recipe, Unit};
use blender_sys::BlenderEngine;
use serde::{Deserialize, Serialize};

/// The only task shape the child accepts. Unknown fields are refused so a
/// newer parent cannot smuggle a second command, extra paths or settings in.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Task {
    pub recipe: Recipe,
    pub unit: Unit,
    /// Only the local launcher constructs the fixed factory-scene probe.
    #[serde(default)]
    pub probe: bool,
    #[cfg(any(target_os = "macos", windows))]
    #[serde(default)]
    pub retain: bool,
}

/// The one bounded receipt a retained child writes after each committed frame.
#[cfg(any(target_os = "macos", windows, test))]
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Done {
    pub unit: Unit,
    pub started_us: u64,
    pub ended_us: u64,
}

impl Task {
    // Both the factory probe and retained units must finish the one Metal
    // retry before the parent sees a failure and retires this lane.
    fn render<T>(
        &self,
        run: impl FnMut() -> Result<T, ba_protocol::CommandError>,
    ) -> Result<T, ba_protocol::CommandError> {
        retry_cold_metal(self.recipe.device == Device::Metal, run)
    }

    pub fn probe(device: Device) -> Self {
        Self {
            recipe: Recipe {
                product: ba_protocol::farm::Product::Sequence,
                device,
                width: 64,
                height: 64,
                percentage: 100,
                samples: 1,
            },
            unit: Unit {
                ordinal: 0,
                frame: 1,
                recipe_index: 0,
            },
            probe: true,
            // A Windows factory probe is single use; only Metal keeps its probe.
            #[cfg(any(target_os = "macos", windows))]
            retain: cfg!(target_os = "macos") && device == Device::Metal,
        }
    }
}

/// Largest task frame accepted from the typed pipe (2 KiB).
const TASK_BYTES: usize = 2 * 1024;
/// The sealed scene is always opened from here, never from a wire value.
#[cfg(target_os = "linux")]
const INPUT: &str = "/in/scene.blend";
/// The only output directory the child may write.
#[cfg(target_os = "linux")]
const OUTPUT_DIR: &str = "/out";
/// The only committed output file.
#[cfg(target_os = "linux")]
const OUTPUT: &str = "/out/frame.png";
/// The worker's input-bundle cap, checked before any allocation.
#[cfg(target_os = "linux")]
const MAX_INPUT_BYTES: u64 = ba_farm::MAX_SCENE as u64;
/// The worker's returned-image cap (256 MiB), checked before writing.
const MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;
/// A run cannot hold more units than Blender's frame range has positions.
const MAX_ORDINAL: u32 = (MAX_FRAME as u32) * 2;
/// A recipe table index is bounded to a small u16-sized table in v1.
const MAX_RECIPE_INDEX: u32 = 0;

/// Private process status, never supplied by a peer. A failed containment
/// proof, slot denial, timeout or lost pipe must not select a different GPU.
pub(super) const BACKEND_UNAVAILABLE: i32 = 78;

#[derive(Debug)]
pub(super) struct BackendUnavailable;

impl std::fmt::Display for BackendUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("factory probe could not initialize the requested GPU")
    }
}

fn render_failure(task: &Task, error: ba_protocol::CommandError, kernels: &str) -> anyhow::Error {
    let message = error.message.to_ascii_lowercase();
    let kernel = kernels == "failed"
        || message.contains("kernel")
            && ["gpu", "cuda", "optix", "hip", "metal", "oneapi", "cycles"]
                .iter()
                .any(|backend| message.contains(backend));
    let failed = task.probe
        && task.recipe.device != Device::Cpu
        && error.code == ba_protocol::ErrorCode::BlenderError
        && kernel;
    let error = anyhow!("farm render failed: {error}");
    if failed {
        error.context(BackendUnavailable)
    } else {
        error
    }
}

#[test]
fn cold_metal_kernel_retries_before_probe_or_unit_failure() {
    use ba_protocol::{CommandError, ErrorCode};
    for device in [Device::Metal, Device::Optix, Device::Cpu] {
        for probe in [true, false] {
            let mut task = Task::probe(device);
            task.probe = probe;
            let mut attempts = 0;
            let result = task.render(|| {
                attempts += 1;
                if attempts == 1 {
                    Err(CommandError::new(
                        ErrorCode::BlenderError,
                        "Metal kernel shader_eval_volume_density was not compiled for this scene",
                    ))
                } else {
                    Ok(())
                }
            });
            assert_eq!(result.is_ok(), device == Device::Metal);
            assert_eq!(attempts, if device == Device::Metal { 2 } else { 1 });
        }
    }
}

#[test]
fn only_gpu_factory_kernel_errors_advance_candidates() {
    use ba_protocol::{CommandError, ErrorCode};
    let kernel = || {
        CommandError::new(
            ErrorCode::BlenderError,
            "Cycles GPU kernel compilation failed",
        )
    };
    let mut task = Task::probe(Device::Optix);
    assert!(render_failure(&task, kernel(), "ready").is::<BackendUnavailable>());
    assert!(
        !render_failure(
            &task,
            CommandError::new(ErrorCode::BlenderError, "write failed"),
            "ready"
        )
        .is::<BackendUnavailable>()
    );
    task.probe = false;
    assert!(!render_failure(&task, kernel(), "failed").is::<BackendUnavailable>());
    assert!(
        !render_failure(&Task::probe(Device::Cpu), kernel(), "failed").is::<BackendUnavailable>()
    );
}

/// Read the initial task and render it. A retained Metal probe, or a
/// Windows GPU child given a reply pipe, can then acknowledge more units of
/// its one sealed offer.
pub(super) fn serve(reply: Option<&str>) -> Result<()> {
    // Containment is proved before Blender, its plugins, drivers or any file
    // from the bundle can run. The child never relaxes this if a proof fails.
    #[cfg(target_os = "linux")]
    platform::prove()?;
    let prepared = platform::prepare_outputs()?;
    #[cfg(windows)]
    let retained = reply.map(windows::Control::open).transpose()?;
    #[cfg(not(windows))]
    anyhow::ensure!(reply.is_none(), "no retained reply pipe on this platform");

    let mut stdin = std::io::stdin().lock();
    let task: Task = ba_protocol::read_frame_with_limit(&mut stdin, TASK_BYTES)
        .context("render child could not read its task frame")?
        .ok_or_else(|| anyhow!("render child received no task"))?;
    let dimensions = validate_task(&task)?;
    drop(stdin);
    #[cfg(windows)]
    windows::first(&task, retained.is_some())?;
    #[cfg(target_os = "macos")]
    let control = metal::start()?;
    if task.recipe.device == Device::Cpu {
        #[cfg(target_os = "linux")]
        {
            // Include the verified input mapping, loaded scene and exact
            // re-save in addition to the fixed render working set.
            let bytes = std::fs::metadata(prepared.input())?.len();
            let address_space = ba_farm::sandbox::render_memory_limit(bytes);
            let limit = libc::rlimit {
                rlim_cur: address_space,
                rlim_max: address_space,
            };
            // SAFETY: the trusted bootstrap only lowers its own address-space limit.
            if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } != 0 {
                bail!("cannot bound render memory");
            }
        }
    }

    let expected_digest = if task.probe {
        let reference = Task::probe(task.recipe.device);
        if task.recipe != reference.recipe || task.unit != reference.unit {
            bail!("invalid reference probe");
        }
        None
    } else {
        Some(input_digest(prepared.input())?)
    };

    let gpu = !matches!(task.recipe.device, Device::Cpu);
    let backend = |error: anyhow::Error| {
        if task.probe && gpu {
            error.context(BackendUnavailable)
        } else {
            error
        }
    };
    let engine = BlenderEngine::init_default(gpu)
        .context("cannot initialise Blender")
        .map_err(backend)?;

    // Baku always compiles auto-run off, but verify what this library reports
    // before opening a file: a mismatched build must not run scene scripts.
    require_autorun_disabled()?;

    if let Some(digest) = &expected_digest {
        engine
            .file_open_copy(prepared.input())
            .context("cannot open the sealed scene")?;
        digest
            .0
            .eligible(&engine)
            .map_err(|why| anyhow!("scene is not eligible for remote rendering: {why}"))?;
        verify_reload(&engine, prepared.input(), digest)?;
    } else {
        // The bundled factory document has a camera and geometry. No peer
        // data is opened on this branch and both RNA keys are fixed.
        engine.rna_set_str("scene.render.engine", "CYCLES")?;
        engine.rna_set_str("scene.cycles.device", if gpu { "GPU" } else { "CPU" })?;
    }
    ensure_backend(&engine, task.recipe).map_err(backend)?;

    #[cfg(any(target_os = "macos", windows))]
    let started = super::timestamp_us();
    let bound = expected_digest
        .as_ref()
        .map(|(bundle, _)| bundle.bind(&engine, task.unit.frame, prepared.scratch()))
        .transpose()?;
    let frame = task
        .render(|| render_farm_unit(&engine, task.recipe, task.unit, prepared.scratch()))
        .map_err(|e| render_failure(&task, e, blender_sys::cycles_kernels_state()))?;
    if let Some(bound) = bound {
        bound.finish()?;
    }
    if gpu && !matches!(blender_sys::cycles_kernels_state(), "none" | "ready") {
        return Err(backend(anyhow!("Cycles kernels not ready")));
    }
    validate_frame(&frame, dimensions)?;
    prepared.write_frame(&frame)?;
    #[cfg(target_os = "macos")]
    if task.retain {
        return control.finish(&engine, &prepared, &task, started);
    }
    #[cfg(windows)]
    if let Some(control) = retained {
        let (bundle, _) = expected_digest.as_ref().context("missing sealed scene")?;
        return control.finish(&engine, &prepared, bundle, &task, started);
    }
    Ok(())
}

/// A Windows GPU child started with `--reply`. Its scene was opened, checked
/// and reload-verified once for the first unit. No later task can open
/// another scene, change the recipe, select a path or start a process; the
/// task pipe only carries the next unit of the same sealed job.
#[cfg(windows)]
mod windows {
    use super::*;
    use anyhow::ensure;
    use std::{fs, io::Read};

    pub(super) struct Control {
        replies: fs::File,
    }

    /// The first task must match how the launcher started this child.
    pub(super) fn first(task: &Task, retained: bool) -> Result<()> {
        ensure!(
            task.retain == retained
                && (!retained || (!task.probe && task.recipe.device != Device::Cpu)),
            "invalid retained task"
        );
        Ok(())
    }

    impl Control {
        pub(super) fn open(value: &str) -> Result<Self> {
            Ok(Self {
                replies: ba_farm::sandbox::windows::child_reply(value)?,
            })
        }

        pub(super) fn finish(
            mut self,
            engine: &BlenderEngine,
            prepared: &platform::Prepared,
            bundle: &Bundle,
            first: &Task,
            started: u64,
        ) -> Result<()> {
            self.reply(first.unit, started)?;
            let output = prepared.scratch().parent().context("missing output")?;
            let mut stale = Scratch::new(prepared.scratch());
            let mut stdin = std::io::stdin().lock();
            let mut count = 0;
            loop {
                // EOF is the launcher retiring this lane; it also kills the job.
                let Some(task) = next(&mut stdin)? else {
                    return Ok(());
                };
                let dimensions = validate_task(&task)?;
                super::retained_next(first, &task)?;
                count += 1;
                let scratch = stale.next(output, count)?;
                let started = super::super::timestamp_us();
                let bound = bundle.bind(engine, task.unit.frame, &scratch)?;
                let png = render_farm_unit(engine, task.recipe, task.unit, &scratch)
                    .map_err(|e| anyhow!("farm render failed: {e}"))?;
                bound.finish()?;
                if !matches!(blender_sys::cycles_kernels_state(), "none" | "ready") {
                    bail!("Cycles kernels not ready");
                }
                validate_frame(&png, dimensions)?;
                prepared.write_frame(&png)?;
                self.reply(task.unit, started)?;
            }
        }

        fn reply(&mut self, unit: Unit, started_us: u64) -> Result<()> {
            ba_protocol::write_frame_with_limit(
                &mut self.replies,
                &super::Done {
                    unit,
                    started_us,
                    ended_us: super::super::timestamp_us(),
                },
                TASK_BYTES,
            )?;
            Ok(())
        }
    }

    fn next(stdin: &mut impl Read) -> Result<Option<Task>> {
        Ok(ba_protocol::read_frame_with_limit(stdin, TASK_BYTES)?)
    }

    /// Per-unit scratch. Windows cannot delete a file Blender still holds
    /// (such as a previous frame's VDB), so each unit gets a new, empty
    /// directory that `create_dir` refuses to reuse. Earlier ones are removed
    /// as soon as they can be; a few still-locked ones may wait for the job
    /// teardown, which removes the whole private tree.
    struct Scratch(Vec<std::path::PathBuf>);

    /// More locked scratch directories than this ends the lane.
    const STALE: usize = 2;

    impl Scratch {
        fn new(first: &std::path::Path) -> Self {
            Self(vec![first.to_path_buf()])
        }

        fn next(&mut self, output: &std::path::Path, count: u64) -> Result<std::path::PathBuf> {
            self.0.retain(|dir| match fs::remove_dir_all(dir) {
                Ok(()) => false,
                Err(error) => error.kind() != std::io::ErrorKind::NotFound,
            });
            ensure!(
                self.0.len() <= STALE,
                "earlier unit scratch is still in use"
            );
            let dir = output.join(format!("pixels-{count}"));
            fs::create_dir(&dir)?;
            self.0.push(dir.clone());
            Ok(dir)
        }
    }

    #[test]
    fn each_unit_gets_fresh_scratch_and_locked_dirs_are_bounded() {
        use std::os::windows::fs::OpenOptionsExt;
        // No sharing, like a file Blender keeps open: it cannot be deleted.
        let hold = |path: std::path::PathBuf| {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open(path)
                .unwrap()
        };
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("pixels");
        fs::create_dir(&first).unwrap();
        fs::write(first.join("frame.vdb"), b"old").unwrap();
        let mut scratch = Scratch::new(&first);
        let one = scratch.next(root.path(), 1).unwrap();
        assert!(!first.exists(), "the first unit's scratch is removed");
        assert!(fs::read_dir(&one).unwrap().next().is_none());
        let held = hold(one.join("held.vdb"));
        let two = scratch.next(root.path(), 2).unwrap();
        assert!(one.exists(), "a locked directory is kept for teardown");
        assert!(fs::read_dir(&two).unwrap().next().is_none());
        let _two = hold(two.join("held.vdb"));
        let three = scratch.next(root.path(), 3).unwrap();
        let _three = hold(three.join("held.vdb"));
        assert!(
            scratch.next(root.path(), 4).is_err(),
            "too many locked directories end the lane"
        );
        drop(held);
        assert!(
            scratch.next(root.path(), 3).is_err(),
            "an existing directory name is never reused"
        );
    }
}

/// A later unit on a retained child: never a probe, always flagged retained,
/// and exactly the first unit's recipe (so the same device and dimensions).
#[cfg(any(windows, all(test, target_os = "macos")))]
fn retained_next(first: &Task, task: &Task) -> Result<()> {
    if task.probe || first.probe || !task.retain || task.recipe != first.recipe {
        bail!("invalid retained task");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn retained_units_keep_the_first_sealed_recipe() {
    let mut first = Task::probe(Device::Optix);
    first.probe = false;
    first.retain = true;
    let mut next = first.clone();
    next.unit.ordinal = 1;
    next.unit.frame = 2;
    assert!(retained_next(&first, &next).is_ok());
    let changes: [fn(&mut Task); 6] = [
        |t| t.probe = true,
        |t| t.retain = false,
        |t| t.recipe.samples += 1,
        |t| t.recipe.device = Device::Cuda,
        |t| t.recipe.width += 1,
        |t| t.recipe.percentage = 50,
    ];
    for change in changes {
        let mut task = next.clone();
        change(&mut task);
        assert!(retained_next(&first, &task).is_err());
    }
    assert!(retained_next(&Task::probe(Device::Optix), &next).is_err());
}

/// A Metal child is retained from its factory probe, since compiling a cold
/// Metal library can take minutes. It can transition once from the bundled
/// reference scene to a single sealed job. (A Windows GPU child is instead
/// retained from its first sealed unit; see `windows` above.) No second
/// open, recipe change, new path or arbitrary daemon invocation is possible
/// on either channel.
#[cfg(target_os = "macos")]
mod metal {
    use super::*;
    use anyhow::ensure;
    use std::{
        fs::{self, File},
        os::fd::{AsRawFd, FromRawFd},
        sync::mpsc::{self, Receiver},
    };

    pub(super) struct Control {
        replies: File,
        tasks: Receiver<Task>,
    }

    pub(super) fn start() -> Result<Control> {
        let sink = fs::OpenOptions::new().write(true).open("/dev/null")?;
        // SAFETY: stdout is the inherited result pipe. Keep a private copy
        // and redirect Blender diagnostics before it is initialized.
        let replies = unsafe {
            let fd = libc::dup(libc::STDOUT_FILENO);
            ensure!(fd >= 0, "missing reply pipe");
            let file = File::from_raw_fd(fd);
            ensure!(
                libc::dup2(sink.as_raw_fd(), libc::STDOUT_FILENO) >= 0,
                "cannot redirect renderer"
            );
            file
        };
        let (tx, tasks) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("farm-parent".into())
            .spawn(move || {
                let mut reader = std::io::stdin().lock();
                while let Ok(Some(task)) =
                    ba_protocol::read_frame_with_limit(&mut reader, TASK_BYTES)
                {
                    if tx.try_send(task).is_err() {
                        break;
                    }
                }
                // SAFETY: EOF fences this disposable lane even inside Blender.
                // No other processes can be created under the Seatbelt policy.
                unsafe { libc::_exit(125) }
            })?;
        Ok(Control { replies, tasks })
    }

    impl Control {
        pub(super) fn finish(
            mut self,
            engine: &BlenderEngine,
            prepared: &platform::Prepared,
            first: &Task,
            started: u64,
        ) -> Result<()> {
            ensure!(
                first.probe && first.recipe.device == Device::Metal,
                "expected trusted warmup"
            );
            self.reply(first.unit, started)?;
            let mut sealed = None;
            loop {
                let task = self.tasks.recv().context("launcher closed")?;
                let dimensions = validate_task(&task)?;
                ensure!(
                    !task.probe && task.retain && task.recipe.device == Device::Metal,
                    "invalid retained task"
                );
                if let Some((recipe, _)) = &sealed {
                    ensure!(*recipe == task.recipe, "the recipe changed");
                } else {
                    let digest = input_digest(prepared.input())?;
                    engine.file_open_copy(prepared.input())?;
                    require_autorun_disabled()?;
                    digest.0.eligible(engine).map_err(anyhow::Error::msg)?;
                    verify_reload(engine, prepared.input(), &digest)?;
                    ensure_backend(engine, task.recipe)?;
                    sealed = Some((task.recipe, digest.0));
                }
                fs::remove_dir_all(prepared.scratch())?;
                fs::create_dir(prepared.scratch())?;
                let started = super::super::timestamp_us();
                let bound = sealed.as_ref().context("missing scene")?.1.bind(
                    engine,
                    task.unit.frame,
                    prepared.scratch(),
                )?;
                let png = task
                    .render(|| render_farm_unit(engine, task.recipe, task.unit, prepared.scratch()))
                    .map_err(|e| anyhow!(e.message))?;
                bound.finish()?;
                validate_frame(&png, dimensions)?;
                prepared.write_frame(&png)?;
                self.reply(task.unit, started)?;
            }
        }
        fn reply(&mut self, unit: Unit, started_us: u64) -> Result<()> {
            ba_protocol::write_frame_with_limit(
                &mut self.replies,
                &super::Done {
                    unit,
                    started_us,
                    ended_us: super::super::timestamp_us(),
                },
                TASK_BYTES,
            )?;
            Ok(())
        }
    }
}

fn validate_task(task: &Task) -> Result<[u32; 2]> {
    let dimensions = task.recipe.dimensions().ok_or_else(|| {
        anyhow!(
            "recipe is outside the farm budget: {}x{} at {}% and {} samples",
            task.recipe.width,
            task.recipe.height,
            task.recipe.percentage,
            task.recipe.samples
        )
    })?;
    if !(-MAX_FRAME..=MAX_FRAME).contains(&task.unit.frame) {
        bail!("unit frame {} is outside Blender's range", task.unit.frame);
    }
    if task.unit.ordinal > MAX_ORDINAL {
        bail!(
            "unit ordinal {} is outside the run bound",
            task.unit.ordinal
        );
    }
    if task.unit.recipe_index > MAX_RECIPE_INDEX {
        bail!(
            "recipe index {} is outside the bound",
            task.unit.recipe_index
        );
    }
    Ok(dimensions)
}

fn input_digest(input: &std::path::Path) -> Result<(Bundle, u64)> {
    let file = std::fs::File::open(input)?;
    // SAFETY: the launcher has sealed this private read-only input for the
    // lifetime of the child; no writer or peer-supplied path is exposed.
    let bytes = unsafe { memmap2::Mmap::map(&file)? };
    let bundle = Bundle::parse(bytes)?;
    let digest = blend_digest::digest_blend(bundle.blend(), &[])
        .map_err(anyhow::Error::msg)?
        .global;
    Ok((bundle, digest))
}

fn verify_reload(
    engine: &BlenderEngine,
    input: &std::path::Path,
    (bundle, expected): &(Bundle, u64),
) -> Result<()> {
    let saved = engine
        .file_save_exact_against(input, bundle.blend())
        .context("cannot re-save the reopened scene")?;
    let digest = blend_digest::digest_exact(&saved, &[], false).map_err(|why| {
        anyhow!("cannot digest the reopened scene although the sealed input was readable: {why}")
    })?;
    if digest.global != *expected {
        bail!("reopened scene digest differs from the sealed input");
    }
    Ok(())
}

fn require_autorun_disabled() -> Result<()> {
    let raw = blender_sys::app::values_json().context("cannot read bpy.app values")?;
    let values: serde_json::Value =
        serde_json::from_str(&raw).context("bpy.app values are not JSON")?;
    match values.get("autoexec") {
        Some(serde_json::Value::Bool(false)) => {}
        _ => bail!("Blender reports script auto-run enabled"),
    }
    if matches!(
        values.get("autoexec_override"),
        Some(serde_json::Value::Bool(true))
    ) {
        bail!("Blender reports a script auto-run override");
    }
    Ok(())
}

/// Make the requested compute backend exact. A CPU recipe runs in a GPU-free
/// process; a GPU recipe must have brought the backend up and switched on at
/// least one device of exactly the requested kind.
fn ensure_backend(engine: &BlenderEngine, recipe: Recipe) -> Result<()> {
    let requested = recipe.device.backend();
    if matches!(recipe.device, Device::Cpu) {
        if engine.gpu_enabled() {
            bail!("a CPU recipe cannot run in a GPU-initialised child");
        }
        let (chosen, _) =
            activate_cycles_device(engine, "CPU").context("cannot pin Cycles to the CPU")?;
        if chosen != "CPU" {
            bail!("Cycles chose {chosen} for a CPU recipe");
        }
        return Ok(());
    }

    if !engine.gpu_enabled() {
        bail!("a {requested} recipe needs a GPU, but the child came up GPU-free");
    }
    // A GPU override can refer to a sealed copy whose saved device is CPU.
    // Change only this disposable scene, after reload verification.
    engine.rna_set_str("scene.cycles.device", "GPU")?;
    let (chosen, _) = activate_cycles_device(engine, requested)
        .with_context(|| format!("cannot activate the {requested} compute backend"))?;
    if chosen != requested {
        bail!("Cycles chose {chosen} for a {requested} recipe");
    }
    let state = enabled_cycles_devices().context("cannot read the Cycles devices")?;
    if state.get("compute_device_type").and_then(|v| v.as_str()) != Some(requested) {
        bail!("Cycles compute device is not {requested}: {state}");
    }
    if state
        .get("devices")
        .and_then(|v| v.as_array())
        .is_none_or(|devices| devices.is_empty())
    {
        bail!("Cycles has no enabled {requested} device");
    }
    if let Some(choice) = scene_cycles_device(engine) {
        let expected = "GPU";
        if choice != expected {
            bail!("scene.cycles.device is {choice}, but the recipe is {requested}");
        }
    }
    Ok(())
}

/// The scene's own Cycles device switch, when the property exists.
fn scene_cycles_device(engine: &BlenderEngine) -> Option<String> {
    engine
        .rna_get_json("scene.cycles.device")
        .ok()
        .and_then(|raw| serde_json::from_str::<String>(&raw).ok())
}

fn validate_frame(frame: &[u8], dimensions: [u32; 2]) -> Result<()> {
    if frame.is_empty() {
        bail!("render produced an empty frame");
    }
    if frame.len() > MAX_FRAME_BYTES {
        bail!(
            "render produced {} bytes, over the {MAX_FRAME_BYTES} byte frame cap",
            frame.len()
        );
    }
    const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    if frame.get(..8) != Some(PNG_SIGNATURE.as_slice())
        || frame.get(12..16) != Some(b"IHDR".as_slice())
        || frame.len() < 24
    {
        bail!("render did not return a PNG frame");
    }
    let chunk_length = u32::from_be_bytes([frame[8], frame[9], frame[10], frame[11]]);
    if chunk_length != 13 {
        bail!("PNG IHDR chunk has length {chunk_length}, expected 13");
    }
    let width = u32::from_be_bytes([frame[16], frame[17], frame[18], frame[19]]);
    let height = u32::from_be_bytes([frame[20], frame[21], frame[22], frame[23]]);
    if [width, height] != dimensions {
        bail!(
            "render produced {width}x{height}, expected {}x{}",
            dimensions[0],
            dimensions[1]
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{INPUT, MAX_INPUT_BYTES, OUTPUT, OUTPUT_DIR};
    use anyhow::{Context, Result, anyhow, bail};
    use std::fs::{self, OpenOptions};
    use std::io::{ErrorKind, Write};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};

    /// A private scratch directory inside `/out`, removed on every exit path.
    pub(super) struct Prepared {
        scratch: PathBuf,
    }

    impl Prepared {
        pub(super) fn input(&self) -> &Path {
            Path::new(INPUT)
        }
        pub(super) fn write_frame(&self, frame: &[u8]) -> Result<()> {
            write_frame(frame)
        }
        pub(super) fn scratch(&self) -> &Path {
            &self.scratch
        }
    }

    impl Drop for Prepared {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.scratch);
        }
    }

    /// Prove that this process is already inside the broker's Linux containment.
    ///
    /// The checks are deliberately about the running process, not about an
    /// environment variable or a wire claim: a private PID namespace with this
    /// process as init, no-new-privs, only loopback networking, a typed stdin
    /// pipe and no inherited sockets, no Baku/user environment, a regular
    /// non-symlinked sealed scene on a read-only mount, a writable `/out`, and
    /// no visible home directories. Anything unprovable is a hard error.
    pub(super) fn prove() -> Result<()> {
        require_bwrap_init()?;
        require_no_new_privs()?;
        require_no_network()?;
        require_pipe_and_no_sockets()?;
        require_scrubbed_environment()?;
        require_paths()?;
        require_mounts()?;
        require_no_user_dirs()?;
        // stdout carried the trusted launcher's one-shot PID report; don't
        // send the renderer's own diagnostic output into that closed pipe.
        use std::os::fd::AsRawFd;
        let sink = OpenOptions::new().write(true).open("/dev/null")?;
        // SAFETY: sink is a live descriptor and the child is single threaded.
        if unsafe { libc::dup2(sink.as_raw_fd(), libc::STDOUT_FILENO) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn status_field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':').map(str::trim))
    }

    /// Require bubblewrap's PID-1 reaper, which owns process-tree teardown.
    fn require_bwrap_init() -> Result<()> {
        let comm = fs::read_to_string("/proc/1/comm").context("cannot read /proc/1/comm")?;
        if !comm.trim().starts_with("bwrap") {
            bail!("PID 1 is {:?}, not bubblewrap's init", comm.trim());
        }
        Ok(())
    }

    fn require_no_new_privs() -> Result<()> {
        let status =
            fs::read_to_string("/proc/self/status").context("cannot read /proc/self/status")?;
        if status_field(&status, "Seccomp") != Some("2")
            || status_field(&status, "CapEff") != Some("0000000000000000")
        {
            bail!("missing syscall filter or ambient capabilities");
        }
        match status_field(&status, "NoNewPrivs") {
            Some("1") => Ok(()),
            other => bail!("NoNewPrivs is {other:?}, not 1"),
        }
    }

    fn require_no_network() -> Result<()> {
        let devices = fs::read_to_string("/proc/net/dev").context("cannot read /proc/net/dev")?;
        let mut interfaces = Vec::new();
        for line in devices.lines().skip(2) {
            if let Some((name, _)) = line.split_once(':') {
                interfaces.push(name.trim().to_string());
            }
        }
        if interfaces.len() != 1 || interfaces[0] != "lo" {
            bail!("private network namespace still has interfaces {interfaces:?}");
        }

        let routes =
            fs::read_to_string("/proc/net/route").context("cannot read /proc/net/route")?;
        for line in routes.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if let Some(interface) = fields.first()
                && *interface != "lo"
            {
                bail!("IPv4 route leaves the private network through {interface}");
            }
        }
        let routes6 = fs::read_to_string("/proc/net/ipv6_route")
            .context("cannot read /proc/net/ipv6_route")?;
        for line in routes6.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if let Some(interface) = fields.last()
                && *interface != "lo"
            {
                bail!("IPv6 route leaves the private network through {interface}");
            }
        }
        Ok(())
    }

    fn require_pipe_and_no_sockets() -> Result<()> {
        let stdin = fs::read_link("/proc/self/fd/0").context("cannot inspect stdin")?;
        if !stdin.to_string_lossy().starts_with("pipe:[") {
            bail!("stdin is not the typed task pipe: {}", stdin.display());
        }
        for entry in fs::read_dir("/proc/self/fd").context("cannot list inherited descriptors")? {
            let entry = entry.context("cannot read an inherited descriptor entry")?;
            let Ok(descriptor) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            if descriptor <= 2 {
                continue;
            }
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if target.to_string_lossy().starts_with("socket:[") {
                bail!(
                    "child inherited a socket at descriptor {descriptor}: {}",
                    target.display()
                );
            }
        }
        Ok(())
    }

    fn require_scrubbed_environment() -> Result<()> {
        const FORBIDDEN: &[&str] = &[
            "DBUS_SESSION_BUS_ADDRESS",
            "DISPLAY",
            "LD_AUDIT",
            "LD_PRELOAD",
            "PYTHONHOME",
            "PYTHONPATH",
            "SSH_AUTH_SOCK",
            "WAYLAND_DISPLAY",
            "XAUTHORITY",
        ];
        for name in FORBIDDEN {
            if std::env::var_os(name).is_some() {
                bail!("environment still carries {name}");
            }
        }
        for (name, value) in std::env::vars_os() {
            let name = name.to_string_lossy();
            if name == "BAKU_LIB_DIR" && value == "/app/lib" {
                continue;
            }
            if name.to_ascii_uppercase().starts_with("BAKU_") {
                bail!("environment still carries {name}");
            }
        }
        for name in [
            "HOME",
            "TMPDIR",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
        ] {
            if let Some(value) = std::env::var_os(name) {
                let path = PathBuf::from(value);
                if !path.starts_with("/jobs")
                    || path
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                {
                    bail!(
                        "{name} points outside the private scratch: {}",
                        path.display()
                    );
                }
            }
        }
        if let Ok(current) = std::env::current_dir()
            && (current.starts_with("/home") || current.starts_with("/root"))
        {
            bail!(
                "child working directory is a user directory: {}",
                current.display()
            );
        }
        Ok(())
    }

    fn require_paths() -> Result<()> {
        let input_dir = fs::symlink_metadata("/in").context("cannot inspect /in")?;
        if input_dir.file_type().is_symlink() || !input_dir.is_dir() {
            bail!("/in is not a plain directory");
        }
        let input =
            fs::symlink_metadata(INPUT).with_context(|| format!("cannot inspect {INPUT}"))?;
        if input.file_type().is_symlink() || !input.is_file() {
            bail!("{INPUT} is not a regular file");
        }
        if input.len() == 0 || input.len() > MAX_INPUT_BYTES {
            bail!("{INPUT} is {} bytes, outside the input budget", input.len());
        }
        let output = fs::symlink_metadata(OUTPUT_DIR)
            .with_context(|| format!("cannot inspect {OUTPUT_DIR}"))?;
        if output.file_type().is_symlink() || !output.is_dir() {
            bail!("{OUTPUT_DIR} is not a plain directory");
        }
        Ok(())
    }

    struct Mount {
        id: String,
        point: PathBuf,
        options: String,
        fstype: String,
    }

    fn unescape_mountinfo(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(character) = rest.chars().next() {
            if character == '\\'
                && let Some(code) = rest.get(1..4)
            {
                let escaped = match code {
                    "040" => Some(' '),
                    "011" => Some('\t'),
                    "012" => Some('\n'),
                    "134" => Some('\\'),
                    _ => None,
                };
                if let Some(escaped) = escaped {
                    out.push(escaped);
                    rest = &rest[4..];
                    continue;
                }
            }
            out.push(character);
            rest = &rest[character.len_utf8()..];
        }
        out
    }

    fn mounts() -> Result<Vec<Mount>> {
        let info = fs::read_to_string("/proc/self/mountinfo")
            .context("cannot read /proc/self/mountinfo")?;
        let mut mounts = Vec::new();
        for line in info.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 6 {
                continue;
            }
            let Some(separator) = fields.iter().position(|field| *field == "-") else {
                continue;
            };
            mounts.push(Mount {
                id: fields[0].to_string(),
                point: PathBuf::from(unescape_mountinfo(fields[4])),
                options: fields[5].to_string(),
                fstype: fields
                    .get(separator + 1)
                    .copied()
                    .unwrap_or_default()
                    .to_string(),
            });
        }
        if mounts.is_empty() {
            bail!("no mount entries were visible");
        }
        Ok(mounts)
    }

    fn covering<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a Mount> {
        mounts
            .iter()
            .filter(|mount| path.starts_with(&mount.point))
            .max_by_key(|mount| mount.point.as_os_str().len())
    }

    fn require_mounts() -> Result<()> {
        let mounts = mounts()?;
        let root = covering(&mounts, Path::new("/")).ok_or_else(|| anyhow!("no mount covers /"))?;
        if !root.options.split(',').any(|option| option == "ro")
            && !matches!(root.fstype.as_str(), "tmpfs" | "ramfs")
        {
            bail!(
                "root filesystem is not a private read-only or tmpfs mount ({}, {})",
                root.fstype,
                root.options
            );
        }

        let input =
            covering(&mounts, Path::new(INPUT)).ok_or_else(|| anyhow!("no sealed mount"))?;
        if input.point != Path::new(INPUT) {
            bail!("missing sealed input");
        }
        if !input.options.split(',').any(|option| option == "ro") {
            bail!("/in is not mounted read-only ({})", input.options);
        }
        let output = covering(&mounts, Path::new(OUTPUT))
            .ok_or_else(|| anyhow!("no mount covers {OUTPUT_DIR}"))?;
        if output.point != Path::new(OUTPUT)
            || output.options.split(',').any(|option| option == "ro")
        {
            bail!("{OUTPUT_DIR} is mounted read-only ({})", output.options);
        }
        if input.id == output.id {
            bail!("/in and /out are the same mount");
        }

        // A host /tmp bind must not become writable scratch. A separate /tmp
        // is accepted only as a private tmpfs/ramfs, or when it resolves into
        // the private output tree.
        if fs::symlink_metadata("/tmp").is_ok() {
            let path = fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
            let temporary =
                covering(&mounts, &path).ok_or_else(|| anyhow!("no mount covers /tmp"))?;
            if temporary.id != root.id
                && !matches!(temporary.fstype.as_str(), "tmpfs" | "ramfs")
                && !path.starts_with(OUTPUT_DIR)
            {
                bail!(
                    "/tmp is a separate writable {} filesystem",
                    temporary.fstype
                );
            }
        }
        Ok(())
    }

    fn require_no_user_dirs() -> Result<()> {
        for path in ["/home", "/root"] {
            match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    bail!("{path} is a symlink");
                }
                Ok(metadata) if !metadata.is_dir() => {
                    bail!("{path} is not a directory");
                }
                Ok(_) => match fs::read_dir(path) {
                    Ok(mut entries) => {
                        if entries.next().is_some() {
                            bail!("{path} still has visible entries");
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::PermissionDenied => {}
                    Err(error) => {
                        return Err(error).with_context(|| format!("cannot list {path}"));
                    }
                },
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::PermissionDenied
                    ) => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("cannot inspect {path}"));
                }
            }
        }
        if fs::symlink_metadata("/run/user").is_ok() {
            bail!("/run/user is visible inside the render child");
        }
        Ok(())
    }

    pub(super) fn prepare_outputs() -> Result<Prepared> {
        let metadata = fs::symlink_metadata(OUTPUT)?;
        if !metadata.file_type().is_file() || metadata.len() != 0 {
            bail!("sealed output is not a fresh, empty regular file");
        }
        let scratch = PathBuf::from("/jobs/render");
        fs::create_dir(&scratch)?;
        Ok(Prepared { scratch })
    }

    pub(super) fn write_frame(frame: &[u8]) -> Result<()> {
        // Only this precreated inode is writable outside the private tmpfs.
        // The broker accepts it only after a successful exit and a fresh,
        // anchored read of exactly one regular file.
        let mut file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(OUTPUT)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != 0 {
            bail!("unexpected output");
        }
        file.write_all(frame)?;
        file.sync_all()?;
        Ok(())
    }
}

#[cfg(any(target_os = "macos", windows))]
mod platform {
    use anyhow::{Result, ensure};
    use std::{
        fs,
        io::Write,
        path::{Path, PathBuf},
    };

    pub(super) struct Prepared {
        pub input: PathBuf,
        output: PathBuf,
        scratch: PathBuf,
    }

    pub(super) fn prepare_outputs() -> Result<Prepared> {
        #[cfg(target_os = "macos")]
        let (input, output) = ba_farm::sandbox::macos::child_paths()?;
        #[cfg(windows)]
        let (input, output) = ba_farm::sandbox::windows::child_paths()?;
        let meta = fs::symlink_metadata(&input)?;
        ensure!(
            meta.is_file() && (1..=ba_farm::MAX_SCENE as u64).contains(&meta.len()),
            "invalid input"
        );
        let scratch = output.join("pixels");
        fs::create_dir(&scratch)?;
        Ok(Prepared {
            input,
            output,
            scratch,
        })
    }

    impl Prepared {
        pub fn scratch(&self) -> &Path {
            &self.scratch
        }
        pub fn input(&self) -> &Path {
            &self.input
        }
        pub fn write_frame(&self, frame: &[u8]) -> Result<()> {
            let output = self.output.join(ba_farm::sandbox::FRAME_FILE);
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(output)?;
            file.write_all(frame)?;
            file.sync_all()?;
            Ok(())
        }
    }
}
