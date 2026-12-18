//! Production farm integration of render.sequence and render.contact_sheet (PLAN §§6–8), and
//! of render.frame's explicit `farm: remote` still.
//!
//! The handlers keep planning, frame order, output names, statistics, MP4 encoding and sheet
//! composition. Only the pixels of individually renderable Cycles frames are distributed, and
//! every lane renders one *indivisible* unit through [`render_farm_unit`] — the same primitive
//! the sandboxed child calls — so the home lane and a worker produce the same bytes for one unit.
//!
//! Nothing here runs unless `config.farm` is on *and* a client is installed on this thread; the
//! feature being compiled in costs nothing else. A run that the farm declines, or a scene that
//! cannot be sealed exactly, stays on the ordinary local path with an actionable warning.

use super::super::{gpu, jobs};
use super::{
    RgbaImage, TempDir, cancelled_render, find_anim_file, frame_png_path, invalid, io_err,
    render_sequence_run, render_tiles_cb, rna_bool, rna_i32, rna_str, unique_path, write_bytes,
};
use crate::CommandContext;
use crate::render_export::fluids::Bundle;
use crate::render_plan;
use ba_protocol::farm::{
    Calibration, Device, Outcome, Placement, Product, Recipe, RemoteReceipt, RenderLane, RunSpec,
    Unit,
};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::time::Instant;

mod split;

pub(super) fn can_split(samples: u32, pixels: u64, height: u64) -> bool {
    let planes = u64::from(ba_protocol::farm::SPLIT_PLANES);
    height * planes <= u64::from(ba_protocol::farm::MAX_SIDE)
        && pixels * planes <= 64_000_000
        && split::blocker(samples).is_none()
}

/// Smallest unit (in pixels) worth distributing: below it, staging and transfer cost more than
/// the render.
const MIN_FARM_UNIT_PIXELS: u64 = 16_384;
/// Upper bound on one returned image, as the worker side allows.
const MAX_RETURNED_BYTES: usize = 256 * 1024 * 1024;
/// Native name of a sequence frame: render.sequence's `frame_####`.
const FRAME_STEM: &str = "frame_";
/// Upper bound on the units one sheet lease asks for (the scheduler caps leases too).
const TILE_CHUNK: u32 = 10;

// --------------------------------------------------------------------------- //
// The unit primitive (shared by the home lane and the child)
// --------------------------------------------------------------------------- //

/// The Cycles backend the next render runs on, as the result reports it: the compute device the
/// session resolved when the scene asks for the GPU and a device is switched on, else the CPU.
fn effective_device(eng: &BlenderEngine) -> Option<Device> {
    if !super::cycles_uses_gpu(eng) {
        return Some(Device::Cpu);
    }
    Device::from_backend(&super::cycles_device_state(eng).compute_type)
}

/// Frame callback of a farm unit: keeps the native frame timing and Blender's break check wired
/// to cancellation, and publishes no progress. Aggregate progress comes from verified commits.
///
/// SAFETY: installed by `ba_render_anim`/`ba_render_frames` on the render thread; `user_data`
/// is null. It calls only thread-local state and the job scope.
unsafe extern "C" fn on_farm_frame(
    _frame: i32,
    _frames_done: i32,
    _total_frames: i32,
    _progress: f32,
    _user_data: *mut c_void,
) {
    super::FRAME_MARKS.with(|marks| marks.borrow_mut().push(Instant::now()));
    if jobs::is_cancelled() {
        jobs::render_cancel_if_ready();
        jobs::stage("cancelling");
    }
}

/// Render settings whose output is not one plain image at the recipe's size, or more than one
/// file per frame: they stay on the ordinary local path, where Blender writes them as it does.
fn unsupported_scene(eng: &BlenderEngine) -> Option<&'static str> {
    if rna_bool(eng, "scene.render.use_multiview") == Some(true) {
        return Some("multiview");
    }
    if rna_bool(eng, "scene.render.use_border") == Some(true) {
        return Some("border");
    }
    None
}

// The native sequence writer preserves depth and planes. Contact sheets
// use our own RGBA8 encoder, independently of these scene settings.
fn sequence_png(depth: Option<&str>, mode: Option<&str>) -> Result<(), &'static str> {
    if depth != Some("8") || !matches!(mode, Some("RGB" | "RGBA")) {
        return Err("png_settings");
    }
    Ok(())
}

#[test]
fn only_8_bit_colour_sequences_can_be_distributed() {
    for mode in ["RGB", "RGBA"] {
        assert!(sequence_png(Some("8"), Some(mode)).is_ok());
        assert_eq!(sequence_png(Some("16"), Some(mode)), Err("png_settings"));
    }
    assert_eq!(sequence_png(Some("8"), Some("BW")), Err("png_settings"));
    assert!(sequence_png(None, Some("RGBA")).is_err());
}

/// Render one indivisible farm unit and return its PNG bytes.
///
/// A [`Product::Sequence`] frame is written by Blender's own native writer through
/// `ba_render_frames` into the fresh, private `dir` (never a user path) and read back as the exact
/// PNG the local sequence path would write, so `frame_####` names, colour modes, frame-dependent
/// settings and negative frames need no re-encoding. A [`Product::Tile`] renders through the
/// pixel path and is encoded as a lossless RGBA PNG. A [`Product::Split`] sample range renders
/// its scene-linear passes into `dir` and returns them as the range's carrier (see `split`).
///
/// This is the primitive the daemon's render child calls: no session state, no user output path,
/// no camera override and no format written to the scene beyond the shim's own guard.
pub fn render_farm_unit(
    eng: &BlenderEngine,
    recipe: Recipe,
    unit: Unit,
    dir: &Path,
) -> Result<Vec<u8>, CommandError> {
    let Some(dims) = recipe.dimensions() else {
        return Err(invalid(
            "The farm recipe is not renderable",
            "Width, height, percentage and samples must all be inside Blender's range.",
        ));
    };
    let engine = rna_str(eng, "scene.render.engine").unwrap_or_default();
    if engine != "CYCLES" {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!(
                "A farm unit renders Cycles frames, but this scene's engine is {}",
                if engine.is_empty() {
                    "unknown"
                } else {
                    engine.as_str()
                }
            ),
        )
        .with_hint("Farm rendering handles Cycles only; render other engines locally."));
    }
    if jobs::is_cancelled() {
        return Err(cancelled_render());
    }
    std::fs::create_dir_all(dir).map_err(|e| {
        io_err(
            format!(
                "Could not create the farm scratch directory {}: {}",
                dir.display(),
                e
            ),
            "Check free space and permissions in the session scratch directory.",
        )
    })?;
    let rendered = match recipe.product {
        Product::Sequence => render_sequence_unit(eng, recipe, unit.frame, dir),
        Product::Tile => render_tile_unit(eng, recipe, dims, unit.frame),
        Product::Split { .. } => split::render_split_unit(eng, recipe, unit.frame, dir),
    };
    // One slot per unit: give it back before the next unit queues, never across transfer.
    gpu::release_slot();
    let png = rendered?;
    let Some(used) = effective_device(eng) else {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            "The farm rendered on a Cycles backend ba does not recognise",
        )
        .with_hint("Render with device CPU or a supported Cycles GPU backend."));
    };
    if recipe.device == Device::Cpu {
        // A CPU recipe may run in a session that has a GPU resolved; it must not have opened it.
        if super::cycles_uses_gpu(eng) {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "The farm unit's recipe is CPU, but this render used the GPU: one job never \
                 mixes Cycles backends",
            )
            .with_hint(
                "Render with device CPU, or with the device the farm matched the scene to.",
            ));
        }
    } else if used != recipe.device {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!(
                "The farm unit rendered on {}, but its recipe is {}: one job never mixes Cycles \
                 backends",
                used.backend(),
                recipe.device.backend()
            ),
        )
        .with_hint("Render with device CPU, or with the device the farm matched the scene to."));
    }
    Ok(png)
}

/// One sequence frame through Blender's native writer into `dir`.
///
/// The recipe's width and height are pre-scale and go with its percentage, exactly as the local
/// chunked path passes them; [`Recipe::dimensions`] is only the resulting pixel size.
fn render_sequence_unit(
    eng: &BlenderEngine,
    recipe: Recipe,
    frame: i32,
    dir: &Path,
) -> Result<Vec<u8>, CommandError> {
    render_sequence_run(
        eng,
        &[frame],
        1,
        [
            recipe.width as i32,
            recipe.height as i32,
            recipe.percentage as i32,
            recipe.samples as i32,
        ],
        dir,
        on_farm_frame,
    )?;
    let path = frame_png_path(dir, frame);
    let path = if path.is_file() {
        path
    } else {
        find_anim_file(dir, FRAME_STEM, frame).ok_or_else(|| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!("The farm render wrote no frame file for frame {frame}"),
            )
        })?
    };
    std::fs::read(&path).map_err(|e| {
        io_err(
            format!(
                "Could not read the rendered frame {}: {}",
                path.display(),
                e
            ),
            "Check free space in the session scratch directory.",
        )
    })
}

/// One contact-sheet tile through the pixel path, encoded as a lossless RGBA PNG.
fn render_tile_unit(
    eng: &BlenderEngine,
    recipe: Recipe,
    [width, height]: [u32; 2],
    frame: i32,
) -> Result<Vec<u8>, CommandError> {
    if recipe.percentage != 100 || [recipe.width, recipe.height] != [width, height] {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            "A farm tile recipe must render at 100% of its pixel size",
        )
        .with_hint("This is a farm protocol mismatch; the unit stayed uncommitted."));
    }
    let (mut images, _) = render_tiles_cb(
        eng,
        None,
        std::slice::from_ref(&frame),
        recipe.width as i32,
        recipe.height as i32,
        recipe.samples as i32,
        -1,
        on_farm_frame,
    )?;
    let Some(image) = images.pop() else {
        return Err(CommandError::new(
            ErrorCode::BlenderError,
            format!("The farm render returned no tile for frame {frame}"),
        )
        .with_hint("Check the Blender console for render errors and retry the unit."));
    };
    if (image.width, image.height) != (width, height) {
        return Err(CommandError::new(
            ErrorCode::BlenderError,
            format!(
                "The rendered tile is {}x{}, expected {}x{}",
                image.width, image.height, width, height
            ),
        )
        .with_hint("Keep the tile size fixed for every unit of one sheet."));
    }
    ba_imaging::encode_png_rgba8(
        image.width,
        image.height,
        &image.data,
        ba_imaging::PngChannels::Rgba,
    )
    .map_err(|e| {
        CommandError::new(
            ErrorCode::InternalError,
            format!("Could not encode the farm tile PNG: {e}"),
        )
    })
}

// --------------------------------------------------------------------------- //
// The home lane: this actor renders local slices of the same run
// --------------------------------------------------------------------------- //

/// This thread as a render lane. `render` produces one indivisible unit through
/// [`render_farm_unit`]; `verified` accepts a unit's checked PNG (local or remote). A unit is
/// staged by ordinal in a fresh private directory, so no pre-existing file can satisfy it.
pub(crate) struct FarmLane<'a> {
    bundle: Option<&'a Bundle>,
    eng: &'a BlenderEngine,
    recipe: Recipe,
    dims: [u32; 2],
    frames: Vec<i32>,
    dir: PathBuf,
    elapsed_ms: Vec<u64>,
    staged: Vec<bool>,
    committed: i32,
    /// Whether this actor's lane rendered at least one unit here (the home GPU is only "warm"
    /// if it did).
    rendered_here: bool,
    /// A remote-only batch: this lane must never render, even if asked.
    remote_only: bool,
}

impl<'a> FarmLane<'a> {
    fn new(
        eng: &'a BlenderEngine,
        recipe: Recipe,
        frames: Vec<i32>,
        dir: PathBuf,
    ) -> Result<Self, CommandError> {
        let Some(dims) = recipe.dimensions() else {
            return Err(invalid(
                "The farm recipe is not renderable",
                "Width, height, percentage and samples must all be inside Blender's range.",
            ));
        };
        std::fs::create_dir_all(&dir).map_err(|e| {
            io_err(
                format!(
                    "Could not create the farm staging directory {}: {}",
                    dir.display(),
                    e
                ),
                "Check free space in the session scratch directory.",
            )
        })?;
        let count = frames.len();
        Ok(Self {
            bundle: None,
            eng,
            recipe,
            dims,
            frames,
            dir,
            elapsed_ms: vec![0; count],
            staged: vec![false; count],
            committed: 0,
            rendered_here: false,
            remote_only: false,
        })
    }

    /// The ordinal this run holds for `unit`, refusing anything it does not expect.
    fn index(&self, unit: &Unit) -> Result<usize, CommandError> {
        let ordinal = unit.ordinal as usize;
        if unit.recipe_index != 0
            || ordinal >= self.frames.len()
            || self.frames[ordinal] != unit.frame
        {
            return Err(CommandError::new(
                ErrorCode::InternalError,
                format!(
                    "The farm asked for unit {} (frame {}, recipe {}), which this run does not \
                     hold",
                    unit.ordinal, unit.frame, unit.recipe_index
                ),
            )
            .with_hint("This is a farm protocol mismatch; the unit stayed uncommitted."));
        }
        Ok(ordinal)
    }

    /// Check `png` and stage it as the unit's image. Only checked bytes are staged.
    fn stage(&mut self, ordinal: usize, png: &[u8]) -> Result<(), CommandError> {
        if png.len() > MAX_RETURNED_BYTES {
            return Err(CommandError::new(
                ErrorCode::ValidationError,
                format!(
                    "A farm result is {} bytes, above the {} byte cap",
                    png.len(),
                    MAX_RETURNED_BYTES
                ),
            )
            .with_hint("Lower the resolution or render the frames locally."));
        }
        render_plan::checked_png(png, self.dims).map_err(|e| {
            CommandError::new(
                ErrorCode::ValidationError,
                format!(
                    "A farm result for frame {} is not a valid image: {e}",
                    self.frames[ordinal]
                ),
            )
            .with_hint("The unit was not committed; the farm retries it or fails the run.")
        })?;
        write_bytes(&self.dir.join(format!("{ordinal:010}.png")), png)?;
        self.staged[ordinal] = true;
        Ok(())
    }

    fn read(&self, ordinal: usize) -> Result<Vec<u8>, CommandError> {
        let path = self.dir.join(format!("{ordinal:010}.png"));
        std::fs::read(&path).map_err(|e| {
            io_err(
                format!(
                    "Could not read the staged farm frame {}: {}",
                    path.display(),
                    e
                ),
                "Check free space in the session scratch directory.",
            )
        })
    }

    fn elapsed(&self) -> &[u64] {
        &self.elapsed_ms
    }

    /// Every unit of the run was staged and checked; nothing else may be published.
    fn verify_all(&self) -> Result<(), CommandError> {
        let missing: Vec<i32> = self
            .frames
            .iter()
            .enumerate()
            .filter(|(ordinal, _)| !self.staged[*ordinal])
            .map(|(_, frame)| *frame)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(CommandError::new(
            ErrorCode::BlenderError,
            format!(
                "The farm run finished with {} uncommitted frame(s)",
                missing.len()
            ),
        )
        .with_hint("Only verified frames are published; retry the render.")
        .with_details(json!({"missing": missing})))
    }
}

impl RenderLane for FarmLane<'_> {
    /// Render one unit here. The unit's scratch directory is freshly created under the run's
    /// private staging directory, so a stale file can never count as this unit's output.
    fn render(&mut self, unit: Unit) -> Result<Vec<u8>, CommandError> {
        let ordinal = self.index(&unit)?;
        if self.remote_only {
            return Err(CommandError::new(
                ErrorCode::InternalError,
                format!(
                    "The farm asked this machine to render frame {} of a remote-only batch",
                    unit.frame
                ),
            )
            .with_hint("This is a farm protocol mismatch; update ba on both machines.")
            .with_details(json!({"reason": "home_render_refused"})));
        }
        if jobs::is_cancelled() {
            return Err(cancelled_render());
        }
        let dir = unique_path(&self.dir, &format!("unit-{ordinal:010}"));
        std::fs::create_dir(&dir).map_err(|e| {
            io_err(
                format!(
                    "Could not create the farm unit directory {}: {}",
                    dir.display(),
                    e
                ),
                "Check free space in the session scratch directory.",
            )
        })?;
        let started = Instant::now();
        let bound = self
            .bundle
            .map(|b| b.bind(self.eng, unit.frame, &dir))
            .transpose()
            .map_err(|e| {
                CommandError::new(ErrorCode::InvalidState, format!("Farm fluid input: {e}"))
            })?;
        let rendered = super::retry_cold_metal(self.recipe.device == Device::Metal, || {
            render_farm_unit(self.eng, self.recipe, unit, &dir)
        });
        if let Some(bound) = bound {
            bound.finish()?;
        }
        let _ = std::fs::remove_dir_all(&dir);
        let png = rendered?;
        self.rendered_here = true;
        self.elapsed_ms[ordinal] = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(png)
    }

    /// A committed unit's checked PNG: stage exactly the bytes that were verified.
    fn verified(&mut self, unit: Unit, png: &[u8], elapsed_ms: u64) -> Result<(), CommandError> {
        let ordinal = self.index(&unit)?;
        if self.staged[ordinal] {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "Duplicate farm receipt",
            ));
        }
        self.stage(ordinal, png)?;
        self.committed += 1;
        if let Some(scope) = jobs::current_scope() {
            // The span includes verified cache hits and earlier repair passes.
            let (base, total) = super::PROGRESS_SPAN.get();
            if self.recipe.product == Product::Sequence && total > 0 {
                let done = (base + self.committed).min(total);
                scope.record_frame(unit.frame, done, total, done as f32 / total as f32);
            } else {
                let total = self.frames.len() as i32;
                scope.record_frame(
                    unit.frame,
                    self.committed,
                    total,
                    0.95 * self.committed as f32 / total as f32,
                );
            }
        }
        if elapsed_ms > 0 {
            self.elapsed_ms[ordinal] = elapsed_ms;
        }
        Ok(())
    }
}

/// Per-invocation receipt: never infer a job's reason from a shared broker snapshot.
#[derive(Default)]
pub(super) struct Report {
    pub warnings: Vec<String>,
    pub ineligibility: Option<serde_json::Value>,
}

impl Report {
    fn local(&mut self, reason: &'static str, warning: String) {
        self.ineligibility
            .get_or_insert_with(|| json!({"reason":reason}));
        self.warnings.push(warning);
    }

    fn home_only(&mut self, detail: serde_json::Value) {
        let reason = detail["reason"].as_str().unwrap_or("worker_unavailable");
        if let (Some(required), Some(available)) = (
            detail["required_bytes"].as_u64(),
            detail["available_bytes"].as_u64(),
        ) {
            self.warnings.push(format!("Rendered locally ({reason}): worker requires {required} bytes, {available} available."));
        } else {
            self.warnings.push(render_plan::local_warning(reason));
        }
        self.ineligibility.get_or_insert(detail);
    }

    fn ready(&mut self, session: &str) -> bool {
        if let Some(reason) = render_plan::with_client(|c| c.ineligible(session))
            .unwrap_or(Some("broker_unavailable"))
        {
            self.local(reason, render_plan::local_warning(reason));
            false
        } else {
            true
        }
    }
}

/// A render class the farm leaves on the ordinary local path, reported to the client and to
/// the caller with an actionable warning.
fn stay_local(session: &str, reason: &'static str, report: &mut Report) {
    render_plan::local_only(session, reason);
    report.local(reason, render_plan::skip_warning(reason));
}

// --------------------------------------------------------------------------- //
// render.sequence
// --------------------------------------------------------------------------- //

/// A single checked export for a take. ba_frames still owns cache lookup,
/// run splitting, repair and verification. The broker sees the entire pending
/// list once per attempt, even if the public chunk cap is one.
pub(super) struct SequenceFarm {
    pub scene: Bundle,
    recipe: Recipe,
    session: String,
    stage: TempDir,
    pub audio: Option<PathBuf>,
    batch: Option<Batch>,
    pub mixed: bool,
    pub provenance: ba_frames::Provenance,
    pub rendered_here: bool,
    /// `--farm remote`: the worker that rendered every frame of the batch.
    pub remote: Option<RemoteReceipt>,
}

struct Batch {
    stage: TempDir,
    frames: Vec<i32>,
    elapsed_ms: Vec<u64>,
}

impl SequenceFarm {
    pub fn directory(&self) -> &Path {
        self.stage.path()
    }

    pub fn publish(
        &self,
        frames: &[i32],
        dir: &Path,
        video: Option<&str>,
    ) -> Result<(), CommandError> {
        let mut files: Vec<_> = frames
            .iter()
            .map(|&frame| {
                (
                    frame_png_path(self.directory(), frame),
                    frame_png_path(dir, frame),
                )
            })
            .collect();
        let cached = self.directory().join("frames.json").is_file();
        if cached {
            for name in ["frame-report.json", "frames.json"] {
                files.push((self.directory().join(name), dir.join(name)));
            }
        }
        if let Some(video) = video {
            files.push((self.directory().join("video.mp4"), PathBuf::from(video)));
        }
        jobs::stage(super::PUBLISH_STAGE);
        ba_supervisor::farm::publication::publish_with_retirement(
            &ba_protocol::platform::runtime_dir(),
            &files,
            || {
                if cached {
                    Ok(Vec::new())
                } else {
                    ba_frames::delivery_sidecars(dir)
                }
            },
            jobs::is_cancelled,
        )
        .map_err(|e| {
            if jobs::is_cancelled() {
                cancelled_render()
            } else {
                io_err(
                    format!("Could not publish the farm render: {e}"),
                    "Check output permissions and free space, then retry.",
                )
            }
        })?;
        Ok(())
    }

    pub fn dispatch(
        &mut self,
        eng: &BlenderEngine,
        missing: Vec<i32>,
        chunk_size: usize,
        calibration: Calibration,
        report: &mut Report,
    ) -> Result<(), CommandError> {
        self.batch = None;
        if missing.len() < 2 {
            stay_local(&self.session, "single_frame", report);
            self.rendered_here = true;
            return Ok(());
        }
        let stage = TempDir(unique_path(self.directory(), "pending"));
        let mut lane = FarmLane::new(eng, self.recipe, missing, stage.path().to_owned())?;
        lane.bundle = Some(&self.scene);
        let spec = RunSpec {
            calibration,
            session: self.session.clone(),
            job: jobs::current_job_id(),
            recipe: self.recipe,
            frames: lane.frames.clone(),
            chunk_size: chunk_size as u32,
            placement: Placement::Shared,
        };
        let outcome = render_plan::run(&spec, &self.scene.bytes, &mut lane)?;
        if matches!(outcome, Outcome::Mixed(_)) {
            self.provenance = ba_frames::Provenance::Mixed;
        }
        match outcome {
            Outcome::Local(reason) => {
                render_plan::local_only(&self.session, reason);
                report.local(reason, render_plan::local_warning(reason));
                self.rendered_here = true;
                return Ok(());
            }
            Outcome::Complete => {}
            Outcome::HomeOnly(detail) => report.home_only(detail),
            Outcome::Mixed(other) if calibration == Calibration::Off => {
                self.mixed = self.recipe.device != other;
                report.warnings.push(format!(
                    "{} contributed frames with farm calibration off. Pixels may differ.",
                    other.backend()
                ));
            }
            Outcome::Mixed(other) if self.recipe.device == other => {
                report.warnings.push(format!(
                    "Mixed Cycles preview: different {} profiles passed a common frame comparison. Pixels can vary across machines.",
                    other.backend()
                ));
            }
            Outcome::Mixed(other) => {
                report.warnings.push(format!(
                    "Mixed Cycles preview: {} and {} passed a common frame comparison. Pixels can vary across devices.",
                    self.recipe.device.backend(),other.backend()));
                self.mixed = true;
            }
            Outcome::Remote(_) => return Err(unrequested_remote()),
        }
        lane.verify_all()?;
        if jobs::is_cancelled() {
            return Err(cancelled_render());
        }
        self.rendered_here |= lane.rendered_here;
        self.batch = Some(Batch {
            stage,
            frames: lane.frames,
            elapsed_ms: lane.elapsed_ms,
        });
        Ok(())
    }

    /// `--farm remote`: every missing frame on one paired worker ([`Placement::Batch`]),
    /// a single sealed scene and no calibration. This lane never renders: any refusal,
    /// loss, failed unit or cancellation is an error and nothing is staged for publication.
    pub fn dispatch_remote(
        &mut self,
        eng: &BlenderEngine,
        missing: Vec<i32>,
        chunk_size: usize,
    ) -> Result<(), CommandError> {
        self.batch = None;
        self.remote = None;
        let stage = TempDir(unique_path(self.directory(), "pending"));
        let mut lane = FarmLane::new(eng, self.recipe, missing, stage.path().to_owned())?;
        lane.remote_only = true;
        let spec = RunSpec {
            calibration: Calibration::Off,
            session: self.session.clone(),
            job: jobs::current_job_id(),
            recipe: self.recipe,
            frames: lane.frames.clone(),
            chunk_size: chunk_size.clamp(1, u32::MAX as usize) as u32,
            placement: Placement::Batch,
        };
        let receipt = match render_plan::run(&spec, &self.scene.bytes, &mut lane)? {
            Outcome::Remote(receipt) => receipt,
            Outcome::Local(reason) => return Err(remote_refusal(reason)),
            Outcome::Complete | Outcome::HomeOnly(_) | Outcome::Mixed(_) => {
                return Err(CommandError::new(
                    ErrorCode::InternalError,
                    "The farm finished a remote batch without a worker receipt",
                )
                .with_hint("This is a farm protocol mismatch; update ba on both machines."));
            }
        };
        if lane.rendered_here {
            return Err(CommandError::new(
                ErrorCode::InternalError,
                "A remote batch rendered a frame on this machine",
            )
            .with_hint("This is a farm protocol mismatch; nothing was published."));
        }
        lane.verify_all()?;
        if jobs::is_cancelled() {
            return Err(cancelled_render());
        }
        if !receipt.exact {
            self.provenance = ba_frames::Provenance::Mixed;
        }
        self.remote = Some(receipt);
        self.batch = Some(Batch {
            stage,
            frames: lane.frames,
            elapsed_ms: lane.elapsed_ms,
        });
        Ok(())
    }

    /// Transfer only the requested run into ba_frames' fresh stage. It
    /// can be on a different filesystem from the actor's scratch.
    pub fn supply(&self, run: &[i32], stage: &Path) -> anyhow::Result<Option<Vec<f64>>> {
        let Some(batch) = &self.batch else {
            return Ok(None);
        };
        let mut times = Vec::with_capacity(run.len());
        for &frame in run {
            let index = batch
                .frames
                .binary_search(&frame)
                .map_err(|_| anyhow::anyhow!("frame {frame} outside the pending farm plan"))?;
            std::fs::copy(
                batch.stage.path().join(format!("{index:010}.png")),
                frame_png_path(stage, frame),
            )?;
            times.push(batch.elapsed_ms[index] as f64);
        }
        Ok(Some(times))
    }
}

pub(super) fn prepare_sequence(
    ctx: &CommandContext<'_>,
    frames: &[i32],
    [width, height, percentage]: [i32; 3],
    samples: Option<i32>,
    audio: Option<&Path>,
    remote: bool,
    report: &mut Report,
) -> Result<Option<SequenceFarm>, CommandError> {
    let session = &ctx.state.session_id;
    if remote {
        // Never local. Refuse here only what no worker can change: the session grant and
        // the broker itself. The 1 Hz snapshot's worker states (offline, busy, no_sandbox)
        // are stale and order-dependent, so the broker judges workers authoritatively.
        if !ctx.config.farm {
            return Err(remote_refusal("farm_disabled"));
        }
        if let Some(
            reason @ ("session_not_granted"
            | "broker_offline"
            | "broker_unavailable"
            | "stale_broker"),
        ) = render_plan::with_client(|c| c.ineligible(session))
            .unwrap_or(Some("broker_unavailable"))
        {
            return Err(remote_refusal(reason));
        }
    } else if !ctx.config.farm || !report.ready(session) {
        return Ok(None);
    }
    let eng = ctx.engine;
    let recipe = (|| {
        if frames.len() < 2 && !remote {
            return Err("single_frame");
        }
        if rna_str(eng, "scene.render.engine").as_deref() != Some("CYCLES") {
            return Err("not_cycles");
        }
        if let Some(reason) = unsupported_scene(eng) {
            return Err(reason);
        }
        sequence_png(
            rna_str(eng, "scene.render.image_settings.color_depth").as_deref(),
            rna_str(eng, "scene.render.image_settings.color_mode").as_deref(),
        )?;
        let device = effective_device(eng).ok_or("unknown_device")?;
        let recipe = render_plan::recipe(
            Product::Sequence,
            device,
            width,
            height,
            percentage,
            samples.unwrap_or(0),
        )
        .ok_or("settings")?;
        let [w, h] = recipe.dimensions().ok_or("settings")?;
        // An explicit remote batch was asked for even when transfer may dominate.
        if !remote && u64::from(w) * u64::from(h) < MIN_FARM_UNIT_PIXELS {
            return Err("small");
        }
        Ok(recipe)
    })();
    let recipe = match recipe {
        Ok(recipe) => recipe,
        Err(reason) if remote => return Err(remote_refusal(reason)),
        Err(reason) => {
            stay_local(session, reason, report);
            return Ok(None);
        }
    };
    crate::render_flush::prepare(eng)?;
    report
        .warnings
        .extend(crate::render_export::metal_texture_warnings());
    let scene = match Bundle::capture(eng, &ctx.state.scratch_dir, frames, true) {
        Ok(Some(bytes)) => bytes,
        Ok(None) if remote => return Err(remote_refusal("empty_export")),
        Ok(None) => return Ok(None),
        Err(reason) if remote => return Err(remote_refusal(reason)),
        Err(reason) => {
            render_plan::local_only(session, reason);
            report.local(reason, render_plan::export_warning(reason));
            return Ok(None);
        }
    };
    let stage = TempDir(unique_path(&ctx.state.scratch_dir, "ba-farm-seq"));
    std::fs::create_dir_all(stage.path()).map_err(|e| {
        io_err(
            format!("Cannot stage farm sequence: {e}"),
            "Check the session scratch directory.",
        )
    })?;
    // Mux audio stays at home; freeze it before dispatch.
    let audio = audio
        .map(|source| {
            let file = stage.path().join("soundtrack");
            std::fs::copy(source, &file).map_err(|e| {
                io_err(
                    format!("Cannot freeze the soundtrack: {e}"),
                    "Check the audio file and scratch space.",
                )
            })?;
            Ok::<_, CommandError>(file)
        })
        .transpose()?;
    Ok(Some(SequenceFarm {
        scene,
        recipe,
        session: session.clone(),
        stage,
        audio,
        batch: None,
        mixed: false,
        provenance: ba_frames::Provenance::Exact,
        rendered_here: false,
        remote: None,
    }))
}

/// Why `render.sequence --farm remote` cannot run, as an error: that mode never falls back
/// to rendering here. `details.reason` is the same code `farm_ineligibility` would carry.
pub(super) fn remote_refusal(reason: &'static str) -> CommandError {
    let scene = match reason {
        "not_cycles" => Some("Set the scene's render engine to CYCLES."),
        "png_settings" => Some("Set the scene's output to 8-bit RGB or RGBA PNG."),
        "multiview" => Some("Turn multiview off; render one view at a time."),
        "border" => Some("Turn the render border off."),
        "unknown_device" => Some("Use CPU or a supported Cycles GPU backend."),
        "settings" => Some("Use a size, percentage and sample count inside Blender's range."),
        "edit_buffers" => Some("Switch the edited object back to Object mode."),
        _ => None,
    };
    let hint = scene
        .or_else(|| render_plan::export_hint(reason))
        .unwrap_or_else(|| render_plan::remote_hint(reason));
    CommandError::new(
        ErrorCode::InvalidState,
        format!(
            "--farm remote could not send this sequence to a worker ({reason}); nothing was \
             rendered or published here"
        ),
    )
    .with_hint(hint)
    .with_details(json!({ "reason": reason }))
}

/// The result's `farm` object for a `--farm remote` sequence, and a warning when the
/// worker's certified profile is not this machine's (no frame was compared).
pub(super) fn sequence_report(
    remote: &RemoteReceipt,
    home: &str,
    frames: usize,
) -> (Value, Option<String>) {
    let (mut report, _) = still_report(remote, home);
    report["frames"] = frames.into();
    report["home_frames"] = 0.into();
    let warning = (!remote.exact).then(|| {
        format!(
            "Rendered remotely on {} with a Cycles profile that differs from this machine's {}: \
             no pixel comparison was made, so frames can differ from a local render.",
            remote.device.backend(),
            home
        )
    });
    (report, warning)
}

// --------------------------------------------------------------------------- //
// render.contact_sheet
// --------------------------------------------------------------------------- //

/// A completed sheet farm run: one decoded tile per entry of the requested missing frames.
pub(crate) struct SheetFarm {
    images: Vec<RgbaImage>,
    elapsed_ms: Vec<f64>,
    rendered_here: bool,
}

impl SheetFarm {
    /// The tiles in requested order, their elapsed ms, and whether this actor rendered any.
    pub(crate) fn into_parts(self) -> (Vec<RgbaImage>, Vec<f64>, bool) {
        (self.images, self.elapsed_ms, self.rendered_here)
    }
}

/// Try the farm for a sheet's missing tiles, in grid order. `None` means the ordinary local
/// path renders them; `Some` holds one decoded tile per entry of `frames` plus its elapsed ms.
///
/// Only a full-quality (`preset scene`) Cycles sheet with no per-cell camera override is
/// distributed: preview presets and per-camera cells stay local, and so does a warm-up render.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_sheet(
    ctx: &mut CommandContext<'_>,
    mode: &str,
    engine: Option<&str>,
    cameras: &[String],
    warmup: bool,
    frames: &[i32],
    (tile_width, tile_height): (u32, u32),
    samples: i32,
    report: &mut Report,
) -> Result<Option<SheetFarm>, CommandError> {
    // A sheet with only cache hits never probes the broker.
    if frames.is_empty() || !report.ready(&ctx.state.session_id) {
        return Ok(None);
    }
    let eng = ctx.engine;
    let session = ctx.state.session_id.clone();
    let unsupported = if mode != "scene" {
        Some("preview")
    } else if warmup {
        Some("warmup")
    } else if !cameras.is_empty() {
        Some("cameras")
    } else {
        None
    };
    if let Some(reason) = unsupported {
        stay_local(&session, reason, report);
        return Ok(None);
    }
    let effective = engine
        .map(str::to_string)
        .or_else(|| rna_str(eng, "scene.render.engine"))
        .unwrap_or_default();
    if effective != "CYCLES" {
        stay_local(&session, "not_cycles", report);
        return Ok(None);
    }
    if let Some(reason) = unsupported_scene(eng) {
        stay_local(&session, reason, report);
        return Ok(None);
    }
    let samples = if samples != 0 {
        samples
    } else {
        rna_i32(eng, "scene.cycles.samples").unwrap_or(0)
    };
    let Some(device) = effective_device(eng) else {
        stay_local(&session, "unknown_device", report);
        return Ok(None);
    };
    let Some(recipe) = render_plan::recipe(
        Product::Tile,
        device,
        tile_width as i32,
        tile_height as i32,
        100,
        samples,
    ) else {
        stay_local(&session, "settings", report);
        return Ok(None);
    };
    let Some([w, h]) = recipe.dimensions() else {
        return Ok(None);
    };
    if u64::from(w) * u64::from(h) < MIN_FARM_UNIT_PIXELS {
        stay_local(&session, "small", report);
        return Ok(None);
    }
    report
        .warnings
        .extend(crate::render_export::metal_texture_warnings());
    let scene = match seal(eng, &ctx.state.scratch_dir) {
        Ok(bytes) => bytes,
        Err(reason) => {
            render_plan::local_only(&session, reason);
            report.local(reason, render_plan::export_warning(reason));
            return Ok(None);
        }
    };
    let stage = TempDir(unique_path(&ctx.state.scratch_dir, "ba-farm-sheet"));
    let mut lane = FarmLane::new(eng, recipe, frames.to_vec(), stage.path().to_path_buf())?;
    let spec = RunSpec {
        calibration: Calibration::Default,
        session: session.clone(),
        job: jobs::current_job_id(),
        recipe,
        frames: frames.to_vec(),
        chunk_size: TILE_CHUNK,
        placement: Placement::Shared,
    };
    let outcome = render_plan::run(&spec, &scene, &mut lane)?;
    match outcome {
        Outcome::Local(reason) => {
            render_plan::local_only(&session, reason);
            report.local(reason, render_plan::local_warning(reason));
            return Ok(None);
        }
        Outcome::Complete => {}
        Outcome::HomeOnly(detail) => report.home_only(detail),
        Outcome::Mixed(_) => {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "Unapproved mixed sheet",
            ));
        }
        Outcome::Remote(_) => return Err(unrequested_remote()),
    }
    lane.verify_all()?;
    if jobs::is_cancelled() {
        return Err(cancelled_render());
    }
    let mut images = Vec::with_capacity(frames.len());
    for (ordinal, frame) in frames.iter().enumerate() {
        let png = lane.read(ordinal)?;
        let (width, height, data) = ba_imaging::decode_rgba8(&png).map_err(|e| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!("Could not decode the farm tile for frame {frame}: {e}"),
            )
            .with_hint("The unit was verified before staging; retry the sheet.")
        })?;
        if (width, height) != (w, h) {
            return Err(CommandError::new(
                ErrorCode::BlenderError,
                format!("The farm tile for frame {frame} is {width}x{height}, expected {w}x{h}"),
            )
            .with_hint("Keep the tile size fixed for every unit of one sheet."));
        }
        images.push(RgbaImage {
            width,
            height,
            data,
        });
    }
    Ok(Some(SheetFarm {
        images,
        elapsed_ms: lane.elapsed().iter().map(|ms| *ms as f64).collect(),
        rendered_here: lane.rendered_here,
    }))
}

// --------------------------------------------------------------------------- //
// render.frame --farm remote
// --------------------------------------------------------------------------- //

/// A still the farm rendered: the checked unit PNG, who rendered it and how long it took.
pub(super) struct Still {
    pub png: Vec<u8>,
    pub render_ms: f64,
    /// The worker that rendered it; None when the home lane rendered it after the farm run had
    /// started (the worker failed, yielded or did not take it in time). For a split still,
    /// Some only when the worker's sample range was rendered and verified on the worker.
    pub remote: Option<RemoteReceipt>,
    /// A split still's sample ranges: `total_samples`, `home_samples` and `worker_samples` as
    /// `[start, end)`, `worker_range_rendered_on` ("worker" or "home"), `denoised`, `adaptive`.
    pub split: Option<Value>,
}

/// The result's `farm` object, and a warning when the worker's profile is not this machine's.
pub(super) fn still_report(remote: &RemoteReceipt, home: &str) -> (Value, Option<String>) {
    let profile = if remote.exact { "exact" } else { "mixed" };
    let report = json!({
        "requested": "remote", "rendered_on": "worker", "worker": remote.worker,
        "device": remote.device.backend(), "profile": profile, "pixel_comparison": false,
    });
    let warning = (!remote.exact).then(|| {
        format!(
            "Rendered remotely on {} with a Cycles profile that differs from this machine's {}: \
             no pixel comparison was made, so it can differ from a local render.",
            remote.device.backend(),
            home
        )
    });
    (report, warning)
}

#[test]
fn remote_still_report_names_the_worker_and_warns_only_when_mixed() {
    let exact = RemoteReceipt {
        device: Device::Metal,
        worker: "ab".repeat(32),
        exact: true,
    };
    let (report, warning) = still_report(&exact, "METAL");
    assert_eq!(report["rendered_on"], "worker");
    assert_eq!(report["worker"], exact.worker);
    assert_eq!(report["device"], "METAL");
    assert_eq!(report["profile"], "exact");
    assert_eq!(report["pixel_comparison"], false);
    assert!(warning.is_none());
    let mixed = RemoteReceipt {
        device: Device::Optix,
        exact: false,
        ..exact
    };
    let (report, warning) = still_report(&mixed, "METAL");
    assert_eq!(report["profile"], "mixed");
    let warning = warning.unwrap();
    assert!(
        warning.contains("OPTIX") && warning.contains("METAL"),
        "{warning}"
    );
    assert!(warning.contains("no pixel comparison"), "{warning}");
}

/// Offer one standard scene still to a paired worker first ([`Placement::Remote`]).
///
/// `None` means nothing was dispatched and the ordinary local path renders the still; the
/// report says why. The caller has already refused per-call overrides, preview presets and
/// output formats other than PNG, so the sealed scene is the scene as it is.
///
/// Calibration: a shared run measures a new profile against the home's own first frame, which
/// a remote-first still never renders. Asking for `remote` accepts, for this one still, any
/// worker the home's existing trust, ABI and mixed-profile policy admits, without a pixel
/// comparison; a mixed profile is reported and warned about. Sequences are unchanged.
///
/// `split`: render the still concurrently here and on the worker over disjoint sample ranges
/// (home first, `max(1, total / 3)` samples; the worker the rest), combined in scene-linear by
/// sample weight, then denoised and colour-managed once here (module `split`). A scene whose
/// result a split cannot reproduce (compositor, sequencer, Freestyle, several view layers, fewer
/// than two samples, passes over the transfer bound) renders on the ordinary local path with its
/// reason. `remote` is Some only when the worker's range was rendered on the worker.
pub(super) fn run_still(
    ctx: &CommandContext<'_>,
    frame: i32,
    [width, height, percentage]: [i32; 3],
    samples: i32,
    split: bool,
    report: &mut Report,
) -> Result<Option<Still>, CommandError> {
    let session = ctx.state.session_id.clone();
    if !ctx.config.farm {
        report.local(
            "farm_disabled",
            "Rendered locally: the farm is off in this session (config farm). \
             `ba status` shows the farm's workers."
                .into(),
        );
        return Ok(None);
    }
    // The 1 Hz snapshot can still show the previous still's lease. The broker
    // checks actual availability again before asking for any scene bytes.
    if let Some(reason) =
        render_plan::with_client(|c| c.ineligible(&session)).unwrap_or(Some("broker_unavailable"))
        && reason != "worker_busy"
    {
        report.local(reason, render_plan::local_warning(reason));
        return Ok(None);
    }
    let eng = ctx.engine;
    let recipe = (|| {
        if rna_str(eng, "scene.render.engine").as_deref() != Some("CYCLES") {
            return Err("not_cycles");
        }
        if let Some(reason) = unsupported_scene(eng) {
            return Err(reason);
        }
        sequence_png(
            rna_str(eng, "scene.render.image_settings.color_depth").as_deref(),
            rna_str(eng, "scene.render.image_settings.color_mode").as_deref(),
        )?;
        let device = effective_device(eng).ok_or("unknown_device")?;
        let samples = if samples != 0 {
            samples
        } else {
            rna_i32(eng, "scene.cycles.samples").unwrap_or(0)
        };
        render_plan::recipe(
            Product::Sequence,
            device,
            width,
            height,
            percentage,
            samples,
        )
        .ok_or("settings")
    })();
    let recipe = match recipe {
        Ok(recipe) => recipe,
        Err(reason) => {
            stay_local(&session, reason, report);
            return Ok(None);
        }
    };
    let ranges = if split {
        match split::blocker(recipe.samples).map_or_else(|| split::recipes(recipe), Err) {
            Ok(ranges) => Some(ranges),
            Err(reason) => {
                render_plan::local_only(&session, reason);
                report.local(reason, split::local_warning(reason));
                return Ok(None);
            }
        }
    } else {
        None
    };
    if crate::render_flush::prepare(eng).is_err() {
        stay_local(&session, "edit_buffers", report);
        return Ok(None);
    }
    report
        .warnings
        .extend(crate::render_export::metal_texture_warnings());
    let scene = match crate::render_export::seal_still(ctx) {
        Ok(bytes) => bytes,
        Err(reason) => {
            render_plan::local_only(&session, reason);
            report.local(reason, render_plan::export_warning(reason));
            return Ok(None);
        }
    };
    if let Some(ranges) = ranges {
        return split::run(
            eng,
            &session,
            &ctx.state.scratch_dir,
            frame,
            ranges,
            &scene,
            report,
        );
    }
    let stage = TempDir(unique_path(&ctx.state.scratch_dir, "ba-farm-still"));
    let mut lane = FarmLane::new(eng, recipe, vec![frame], stage.path().to_path_buf())?;
    // Explicit: a remote still is never compared with a home frame.
    let spec = RunSpec {
        calibration: Calibration::Off,
        session: session.clone(),
        job: jobs::current_job_id(),
        recipe,
        frames: vec![frame],
        chunk_size: 1,
        placement: Placement::Remote,
    };
    let remote = match render_plan::run(&spec, &scene, &mut lane)? {
        Outcome::Local(reason) => {
            render_plan::local_only(&session, reason);
            report.local(reason, render_plan::local_warning(reason));
            return Ok(None);
        }
        Outcome::Remote(receipt) => Some(receipt),
        // Home rendered the one unit inside the farm run: never render it again.
        Outcome::HomeOnly(detail) => {
            report.home_only(detail);
            None
        }
        Outcome::Complete | Outcome::Mixed(_) => {
            return Err(CommandError::new(
                ErrorCode::InternalError,
                "The farm finished a remote still without saying who rendered it",
            )
            .with_hint("This is a farm protocol mismatch; update ba on both machines."));
        }
    };
    lane.verify_all()?;
    if jobs::is_cancelled() {
        return Err(cancelled_render());
    }
    Ok(Some(Still {
        png: lane.read(0)?,
        render_ms: lane.elapsed()[0] as f64,
        remote,
        split: None,
    }))
}

/// A `farm: remote` still that differs from the saved scene renders locally. The broker hears
/// the reason only in a session whose farm is on.
pub(super) fn still_stays_local(
    ctx: &CommandContext<'_>,
    reason: &'static str,
    report: &mut Report,
) {
    if ctx.config.farm {
        render_plan::local_only(&ctx.state.session_id, reason);
    }
    report.local(reason, render_plan::skip_warning(reason));
}

fn unrequested_remote() -> CommandError {
    CommandError::new(
        ErrorCode::InternalError,
        "The farm placed a shared run as a remote still",
    )
    .with_hint("This is a farm protocol mismatch; update ba on both machines.")
}

// --------------------------------------------------------------------------- //
// Publishing
// --------------------------------------------------------------------------- //

/// Seal the scene for a worker; the one place this crate names the exporter.
fn seal(eng: &BlenderEngine, scratch: &Path) -> Result<memmap2::Mmap, &'static str> {
    crate::render_export::seal(eng, scratch)
}

#[cfg(test)]
fn with_farm_plan(test: impl FnOnce(&CommandContext<'_>) + Send + 'static) {
    struct Ready;
    impl ba_protocol::farm::FarmClient for Ready {
        fn available(&self, _: &str) -> bool {
            true
        }
        fn local_only(&self, _: &str, _: &'static str) {}
        fn run(
            &self,
            _: &RunSpec,
            _: &[u8],
            _: &mut dyn RenderLane,
        ) -> Result<Outcome, CommandError> {
            unreachable!()
        }
    }
    blender_sys::shared_engine(move |engine| {
        engine.file_reset(256, 256, 1, 24).unwrap();
        engine.rna_set_str("scene.render.engine", "CYCLES").unwrap();
        engine
            .rna_set_str("scene.render.image_settings.file_format", "PNG")
            .unwrap();
        let ctx = CommandContext {
            engine,
            state: &mut crate::SessionState::new("farm-png"),
            config: &mut ba_protocol::BaConfig {
                farm: true,
                ..Default::default()
            },
            registry: &ba_spec::SpecRegistry::load_all(),
            registered_commands: &[],
        };
        render_plan::install(Some(Box::new(Ready)));
        test(&ctx);
        render_plan::install(None);
        engine.file_reset(256, 256, 1, 24).unwrap();
    });
}

#[test]
fn unsupported_png_settings_stay_local_before_export() {
    with_farm_plan(|ctx| {
        let engine = ctx.engine;
        for (depth, mode) in [("16", "RGB"), ("8", "BW")] {
            engine
                .rna_set_str("scene.render.image_settings.color_depth", depth)
                .unwrap();
            engine
                .rna_set_str("scene.render.image_settings.color_mode", mode)
                .unwrap();
            let mut report = Report::default();
            let plan = prepare_sequence(
                ctx,
                &[1, 2],
                [256, 256, 100],
                Some(1),
                None,
                false,
                &mut report,
            )
            .unwrap();
            assert!(plan.is_none());
            assert_eq!(report.ineligibility.unwrap()["reason"], "png_settings");
        }
    });
}

#[test]
fn farm_plan_names_oversized_texture_before_worker_dispatch() {
    use crate::handlers::asset::{
        Handles,
        rna::{Arg, R},
    };
    with_farm_plan(|ctx| {
        {
            let _scope = Handles::acquire().unwrap();
            let images = R::data().unwrap().ptr("images").unwrap();
            images
                .make("new", &[Arg::Str("Earth"), Arg::Num(24000.), Arg::Num(2.)])
                .unwrap();
        }
        let mut report = Report::default();
        let _plan = prepare_sequence(
            ctx,
            &[1, 2],
            [256, 256, 100],
            Some(1),
            None,
            false,
            &mut report,
        )
        .unwrap();
        assert!(report.warnings.iter().any(|warning|warning.contains("Earth (24000x2) exceeds Metal 16384 px texture limit; resize to <=16384 px for Mac GPU workers")), "{:?}",report.warnings);
    });
}

/// What the scripted broker does with a remote still.
#[cfg(test)]
#[derive(Clone, Copy)]
enum Script {
    BusySnapshot,
    /// A worker on this backend rendered it and the broker verified it.
    Worker(Device, bool),
    /// No lease was issued: the ordinary local path must render it.
    Declined,
    /// The farm ran the still, but the home lane rendered it after the worker could not.
    Home,
    /// The job was cancelled while the broker waited for the worker.
    Cancelled,
}

/// The remote-still contract against the real handler, the real sealed export and real
/// Blender, with only the broker scripted. Returns the result, how often the broker ran and
/// the first published pixel.
#[cfg(test)]
fn remote_still(
    script: Script,
    params: Value,
) -> (Result<Value, CommandError>, usize, Option<[u8; 4]>) {
    remote_still_in("CYCLES", script, params)
}

#[cfg(test)]
fn remote_still_in(
    scene_engine: &'static str,
    script: Script,
    params: Value,
) -> (Result<Value, CommandError>, usize, Option<[u8; 4]>) {
    use std::{cell::Cell, rc::Rc};
    struct Broker(Script, Rc<Cell<usize>>);
    impl ba_protocol::farm::FarmClient for Broker {
        fn available(&self, _: &str) -> bool {
            true
        }
        fn ineligible(&self, _: &str) -> Option<&'static str> {
            matches!(self.0, Script::BusySnapshot).then_some("worker_busy")
        }
        fn local_only(&self, _: &str, _: &'static str) {}
        fn run(
            &self,
            spec: &RunSpec,
            scene: &[u8],
            lane: &mut dyn RenderLane,
        ) -> Result<Outcome, CommandError> {
            self.1.set(self.1.get() + 1);
            assert_eq!(spec.placement, Placement::Remote);
            assert_eq!(spec.calibration, Calibration::Off);
            assert_eq!(spec.recipe.product, Product::Sequence);
            assert_eq!(spec.frames, [3]);
            assert!(scene.starts_with(b"BLENDER"));
            let unit = Unit {
                ordinal: 0,
                frame: 3,
                recipe_index: 0,
            };
            let (device, exact) = match self.0 {
                Script::BusySnapshot => (Device::Optix, false),
                Script::Declined => return Ok(Outcome::Local("worker_unavailable")),
                Script::Cancelled => {
                    return Err(CommandError::new(
                        ErrorCode::JobCancelled,
                        "Render cancelled",
                    ));
                }
                Script::Home => {
                    let png = lane.render(unit)?;
                    lane.verified(unit, &png, 4)?;
                    return Ok(Outcome::HomeOnly(json!({"reason": "remote_timeout"})));
                }
                Script::Worker(device, exact) => (device, exact),
            };
            let [w, h] = spec.recipe.dimensions().unwrap();
            let pixels = [200, 40, 10, 255].repeat((w * h) as usize);
            let png =
                ba_imaging::encode_png_rgba8(w, h, &pixels, ba_imaging::PngChannels::Rgba).unwrap();
            lane.verified(unit, &png, 9)?;
            Ok(Outcome::Remote(RemoteReceipt {
                device,
                worker: "cd".repeat(32),
                exact,
            }))
        }
    }
    blender_sys::shared_engine(move |engine| {
        farm_test_scene(engine, scene_engine);
        let calls = Rc::new(Cell::new(0));
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::SessionState::new("farm-still");
        let mut config = ba_protocol::BaConfig {
            farm: true,
            ..Default::default()
        };
        let registry = ba_spec::SpecRegistry::load_all();
        let mut ctx = CommandContext {
            engine,
            state: &mut state,
            config: &mut config,
            registry: &registry,
            registered_commands: &[],
        };
        let mut params = params;
        let path = dir.path().join("still.png");
        params["path"] = json!(path);
        render_plan::install(Some(Box::new(Broker(script, calls.clone()))));
        let result = super::handle_frame(&mut ctx, &params);
        render_plan::install(None);
        engine.file_reset(256, 256, 1, 24).unwrap();
        let pixel = result.as_ref().ok().map(|result| {
            let written = std::fs::read(&path).unwrap();
            let (w, h, pixels) = ba_imaging::decode_rgba8(&written).unwrap();
            assert_eq!([w, h], [result["width"].as_u64().unwrap() as u32; 2]);
            pixels[..4].try_into().unwrap()
        });
        if result.is_err() {
            assert!(!path.exists(), "a failed farm still published an image");
        }
        (result, calls.get(), pixel)
    })
}

/// A 64x64 CPU Cycles (or `scene_engine`) scene with 8-bit PNG output and a scene camera.
#[cfg(test)]
fn farm_test_scene(engine: &BlenderEngine, scene_engine: &str) {
    engine.file_reset(64, 64, 1, 24).unwrap();
    engine
        .rna_set_str("scene.render.engine", scene_engine)
        .unwrap();
    engine.rna_set_str("scene.cycles.device", "CPU").unwrap();
    engine
        .rna_set_str("scene.render.image_settings.file_format", "PNG")
        .unwrap();
    engine
        .rna_set_str("scene.render.image_settings.color_depth", "8")
        .unwrap();
    {
        use crate::handlers::asset::{
            Handles,
            rna::{Arg, R},
        };
        let _scope = Handles::acquire().unwrap();
        let main = R::data().unwrap();
        let name = Arg::Str("Shot");
        let data = main.ptr("cameras").unwrap().make("new", &[name]).unwrap();
        let camera = main
            .ptr("objects")
            .unwrap()
            .make("new", &[name, Arg::Ptr(data)])
            .unwrap();
        R::context()
            .and_then(|c| c.ptr("scene")?.ptr("collection")?.ptr("objects"))
            .unwrap()
            .exec("link", &[Arg::Ptr(camera)])
            .unwrap();
    }
    super::set_camera_pointer(engine, "scene.camera", Some("Shot")).unwrap();
}

#[cfg(test)]
fn still_params(extra: Value) -> Value {
    let mut params = json!({"farm": "remote", "frame": 3, "width": 32, "height": 32,
                            "samples": 1, "attach": "none"});
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    params
}

#[test]
fn a_remote_still_reports_the_backend_the_worker_used() {
    let (result, calls, _) = remote_still(Script::BusySnapshot, still_params(json!({})));
    assert_eq!(calls, 1);
    assert_eq!(result.unwrap()["farm"]["rendered_on"], "worker");
    let (result, calls, pixel) = remote_still(
        Script::Worker(Device::Optix, false),
        still_params(json!({"width": 48, "height": 48, "samples": 2})),
    );
    let result = result.unwrap();
    assert_eq!(calls, 1);
    // The worker's OptiX, never this machine's backend or the sequence-only MIXED.
    assert_eq!(result["device"], "OPTIX", "{result}");
    assert!(!result.to_string().contains("MIXED"), "{result}");
    assert_eq!(result["farm"]["rendered_on"], "worker");
    assert_eq!(result["farm"]["device"], "OPTIX");
    assert_eq!(result["farm"]["worker"], "cd".repeat(32));
    assert_eq!(result["farm"]["profile"], "mixed");
    assert_eq!(result["first_render_in_session"], false);
    assert_eq!(result["render_ms"], 9.0);
    assert!(result.get("farm_ineligibility").is_none());
    let warning = result["warnings"][0].as_str().unwrap();
    assert!(warning.contains("OPTIX") && warning.contains("no pixel comparison"));
    // The worker's flat colour, not a local render, re-encoded as the scene's colour mode.
    assert_eq!(pixel.unwrap()[..3], [200, 40, 10]);

    // The same backend and certified profile: no mixed-profile warning.
    let (result, _, _) = remote_still(Script::Worker(Device::Cpu, true), still_params(json!({})));
    let result = result.unwrap();
    assert_eq!(result["device"], "CPU");
    assert_eq!(result["farm"]["profile"], "exact");
    assert_eq!(result["warnings"], json!([]));
}

#[test]
fn a_still_home_rendered_inside_the_farm_run_reports_this_machine() {
    let (result, calls, _) = remote_still(Script::Home, still_params(json!({})));
    let result = result.unwrap();
    assert_eq!(calls, 1);
    assert_eq!(result["device"], "CPU", "{result}");
    assert_eq!(result["farm"]["rendered_on"], "home");
    assert_eq!(result["farm"]["device"], "CPU");
    assert_eq!(result["farm"]["dispatched"], true);
    assert!(result["farm"].get("worker").is_none());
    assert_eq!(result["farm_ineligibility"]["reason"], "remote_timeout");
    assert!(!result.to_string().contains("MIXED"), "{result}");
}

#[test]
fn a_cancelled_remote_still_publishes_nothing_and_never_renders_locally() {
    let (result, calls, _) = remote_still(Script::Cancelled, still_params(json!({})));
    assert_eq!(calls, 1);
    assert_eq!(result.unwrap_err().code, ErrorCode::JobCancelled);
}

#[test]
fn a_declined_or_overridden_remote_still_renders_locally() {
    let (result, calls, _) = remote_still(Script::Declined, still_params(json!({})));
    let result = result.unwrap();
    assert_eq!(calls, 1);
    assert_eq!(result["farm"]["rendered_on"], "home");
    assert_eq!(result["farm"]["dispatched"], false);
    assert_eq!(result["farm_ineligibility"]["reason"], "worker_unavailable");
    assert_eq!(result["device"], "CPU");
    // A per-call override never seals or dispatches the scene.
    let worker = Script::Worker(Device::Optix, false);
    let (result, calls, _) = remote_still(worker, still_params(json!({"film_transparent": true})));
    let result = result.unwrap();
    assert_eq!(calls, 0);
    assert_eq!(result["farm_ineligibility"]["reason"], "overrides");
    assert_eq!(result["farm"]["rendered_on"], "home");
    // Without farm remote, the farm is never consulted.
    let mut params = still_params(json!({}));
    params.as_object_mut().unwrap().remove("farm");
    let (result, calls, _) = remote_still(worker, params);
    let result = result.unwrap();
    assert_eq!(calls, 0);
    assert!(result.get("farm").is_none() && result.get("farm_ineligibility").is_none());
}

#[test]
fn an_eevee_scene_rendered_on_cycles_here_stays_local_as_not_cycles() {
    let worker = Script::Worker(Device::Optix, false);
    let (result, calls, _) = remote_still_in("BLENDER_EEVEE", worker, still_params(json!({})));
    let result = result.unwrap();
    assert_eq!(calls, 0);
    assert_eq!(
        result["farm_ineligibility"]["reason"], "not_cycles",
        "{result}"
    );
    assert_eq!(result["farm"]["rendered_on"], "home");
    assert_ne!(result["device"], "OPTIX");
}

// --------------------------------------------------------------------------- //
// render.sequence --farm remote
// --------------------------------------------------------------------------- //

/// What the scripted broker does with a sequence run.
#[cfg(test)]
#[derive(Clone)]
enum SeqScript {
    /// A worker on this backend rendered and the broker verified every frame.
    Worker(Device, bool),
    /// The broker stopped the batch with this reason (as the IPC client reports it).
    Failed(&'static str),
    /// An older broker refused the placement before any upload.
    Outdated,
    /// A broken broker hands this machine a unit of the batch.
    AskHome,
    /// A shared run: decline it, so the ordinary local path renders.
    Decline,
    /// The 1 Hz snapshot reports this reason; the broker itself accepts (CPU, exact).
    Snapshot(&'static str),
}

#[cfg(test)]
struct BatchRun {
    result: Result<Value, CommandError>,
    specs: Vec<RunSpec>,
    /// frame_*.png files in out_dir, sorted, and the first pixel of the first one.
    published: Vec<String>,
    pixel: Option<[u8; 4]>,
}

/// The remote-batch contract against the real sequence handler, the real sealed export and
/// real Blender, with only the broker scripted.
#[cfg(test)]
fn remote_sequence(
    scene_engine: &'static str,
    farm: bool,
    script: SeqScript,
    params: Value,
) -> BatchRun {
    use std::{cell::RefCell, rc::Rc};
    struct Broker(SeqScript, Rc<RefCell<Vec<RunSpec>>>);
    impl ba_protocol::farm::FarmClient for Broker {
        fn available(&self, _: &str) -> bool {
            true
        }
        fn ineligible(&self, _: &str) -> Option<&'static str> {
            match self.0 {
                SeqScript::Snapshot(reason) => Some(reason),
                _ => None,
            }
        }
        fn local_only(&self, _: &str, _: &'static str) {}
        fn run(
            &self,
            spec: &RunSpec,
            scene: &[u8],
            lane: &mut dyn RenderLane,
        ) -> Result<Outcome, CommandError> {
            self.1.borrow_mut().push(spec.clone());
            assert!(scene.starts_with(b"BLENDER"));
            assert_eq!(spec.recipe.product, Product::Sequence);
            let units = || {
                spec.frames
                    .iter()
                    .enumerate()
                    .map(|(ordinal, &frame)| Unit {
                        ordinal: ordinal as u32,
                        frame,
                        recipe_index: 0,
                    })
            };
            let (device, exact) = match &self.0 {
                SeqScript::Decline => return Ok(Outcome::Local("worker_unavailable")),
                SeqScript::Outdated => return Ok(Outcome::Local("broker_refused")),
                SeqScript::Failed(reason) => {
                    return Err(CommandError::new(
                        ErrorCode::InvalidState,
                        format!("The remote batch stopped ({reason})"),
                    )
                    .with_details(json!({"reason": reason, "verified": 1})));
                }
                SeqScript::AskHome => {
                    let unit = units().next().unwrap();
                    lane.render(unit)?;
                    unreachable!("the batch lane rendered a unit");
                }
                SeqScript::Worker(device, exact) => (*device, *exact),
                SeqScript::Snapshot(_) => (Device::Cpu, true),
            };
            let [w, h] = spec.recipe.dimensions().unwrap();
            for unit in units() {
                let pixels = [200, 40, unit.ordinal as u8, 255].repeat((w * h) as usize);
                let png =
                    ba_imaging::encode_png_rgba8(w, h, &pixels, ba_imaging::PngChannels::Rgba)
                        .unwrap();
                lane.verified(unit, &png, 11)?;
            }
            Ok(Outcome::Remote(RemoteReceipt {
                device,
                worker: "ef".repeat(32),
                exact,
            }))
        }
    }
    blender_sys::shared_engine(move |engine| {
        farm_test_scene(engine, scene_engine);
        let specs = Rc::new(RefCell::new(Vec::new()));
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::SessionState::new("farm-batch");
        state.scratch_dir = dir.path().join("scratch");
        std::fs::create_dir_all(&state.scratch_dir).unwrap();
        let mut config = ba_protocol::BaConfig {
            farm,
            ..Default::default()
        };
        let registry = ba_spec::SpecRegistry::load_all();
        let mut ctx = CommandContext {
            engine,
            state: &mut state,
            config: &mut config,
            registry: &registry,
            registered_commands: &[],
        };
        let out = dir.path().join("out");
        let mut params = params;
        params["out_dir"] = json!(out);
        render_plan::install(Some(Box::new(Broker(script, specs.clone()))));
        let result = super::handle_sequence(&mut ctx, &params);
        render_plan::install(None);
        engine.file_reset(256, 256, 1, 24).unwrap();
        let mut published: Vec<String> = std::fs::read_dir(&out)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .filter(|name| name.starts_with("frame_"))
                    .collect()
            })
            .unwrap_or_default();
        published.sort();
        let pixel = published.first().map(|name| {
            let (_, _, pixels) =
                ba_imaging::decode_rgba8(&std::fs::read(out.join(name)).unwrap()).unwrap();
            pixels[..4].try_into().unwrap()
        });
        let specs = specs.borrow().clone();
        BatchRun {
            result,
            specs,
            published,
            pixel,
        }
    })
}

#[cfg(test)]
fn batch_params(extra: Value) -> Value {
    let mut params = json!({"farm": "remote", "frame_start": 1, "frame_end": 3, "width": 32,
                            "height": 32, "samples": 1});
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    params
}

#[test]
fn a_remote_batch_publishes_only_worker_frames_and_names_the_worker() {
    let run = remote_sequence(
        "CYCLES",
        true,
        SeqScript::Worker(Device::Optix, false),
        batch_params(json!({"chunk_size": 2})),
    );
    let result = run.result.unwrap();
    // One run for every frame: remote-only, uncalibrated, the caller's lease cap.
    assert_eq!(run.specs.len(), 1);
    let spec = &run.specs[0];
    assert_eq!(spec.placement, Placement::Batch);
    assert_eq!(spec.calibration, Calibration::Off);
    assert_eq!(spec.frames, [1, 2, 3]);
    assert_eq!(spec.chunk_size, 2);
    assert_eq!(spec.recipe.device, Device::Cpu, "the recipe is the scene's");
    assert_eq!(
        run.published,
        ["frame_0001.png", "frame_0002.png", "frame_0003.png"]
    );
    assert_eq!(run.pixel.unwrap()[..3], [200, 40, 0], "the worker's pixels");
    // The worker's backend, never this machine's or MIXED.
    assert_eq!(result["device"], "OPTIX", "{result}");
    let farm = &result["farm"];
    assert_eq!(farm["requested"], "remote");
    assert_eq!(farm["rendered_on"], "worker");
    assert_eq!(farm["worker"], "ef".repeat(32));
    assert_eq!(farm["device"], "OPTIX");
    assert_eq!(farm["profile"], "mixed");
    assert_eq!(farm["pixel_comparison"], false);
    assert_eq!(farm["frames"], 3);
    assert_eq!(farm["home_frames"], 0);
    assert_eq!(result["frames_rendered"], 3);
    assert_eq!(result["first_render_in_session"], false);
    assert_eq!(
        result["frame_reuse"],
        json!({"enabled": false, "reason": "farm_remote"})
    );
    assert!(result.get("farm_ineligibility").is_none());
    let warnings = result["warnings"].to_string();
    assert!(
        warnings.contains("OPTIX") && warnings.contains("no pixel comparison"),
        "{warnings}"
    );
    // The result fits the published schema.
    let spec = ba_spec::SpecRegistry::find_command("render.sequence").unwrap();
    let schema = &spec.result_schema["properties"]["farm"];
    for key in schema["required"].as_array().unwrap() {
        assert!(farm.get(key.as_str().unwrap()).is_some(), "{key}");
    }
    for key in farm.as_object().unwrap().keys() {
        assert!(schema["properties"].get(key).is_some(), "{key}");
    }

    // An exact profile: no warning.
    let run = remote_sequence(
        "CYCLES",
        true,
        SeqScript::Worker(Device::Cpu, true),
        batch_params(json!({})),
    );
    let result = run.result.unwrap();
    assert_eq!(result["device"], "CPU");
    assert_eq!(result["farm"]["profile"], "exact");
    assert!(
        !result["warnings"]
            .to_string()
            .contains("no pixel comparison")
    );
}

#[test]
fn a_single_frame_remote_batch_still_goes_to_the_worker() {
    let run = remote_sequence(
        "CYCLES",
        true,
        SeqScript::Worker(Device::Optix, true),
        batch_params(json!({"frame_start": 2, "frame_end": 2})),
    );
    let result = run.result.unwrap();
    assert_eq!(run.specs.len(), 1);
    assert_eq!(run.specs[0].frames, [2]);
    assert_eq!(run.published, ["frame_0002.png"]);
    assert_eq!(result["farm"]["frames"], 1);
}

#[test]
fn a_failed_or_refused_remote_batch_publishes_nothing_and_renders_nothing() {
    for (script, reason) in [
        (SeqScript::Failed("worker_offline"), "worker_offline"),
        (SeqScript::Failed("remote_timeout"), "remote_timeout"),
        (SeqScript::Outdated, "broker_refused"),
        (SeqScript::AskHome, "home_render_refused"),
    ] {
        let run = remote_sequence("CYCLES", true, script, batch_params(json!({})));
        let error = run.result.unwrap_err();
        assert_eq!(
            run.specs.len(),
            1,
            "{reason}: dispatched once, never retried"
        );
        assert!(
            run.published.is_empty(),
            "{reason}: published {:?}",
            run.published
        );
        assert_eq!(
            error.details.as_ref().unwrap()["reason"],
            reason,
            "{}",
            error.message
        );
        if reason == "broker_refused" {
            assert!(
                error
                    .fix_hint
                    .as_deref()
                    .unwrap_or_default()
                    .contains("predates remote batches")
            );
            assert!(
                error.message.contains("nothing was rendered"),
                "{}",
                error.message
            );
        }
    }
}

#[test]
fn unsupported_or_conflicting_remote_batches_fail_before_any_dispatch() {
    // Asking for a shared-frame comparison that remote never makes.
    for calibration in ["default", "strict"] {
        let run = remote_sequence(
            "CYCLES",
            true,
            SeqScript::Worker(Device::Optix, true),
            batch_params(json!({"farm_calibration": calibration})),
        );
        assert_eq!(run.result.unwrap_err().code, ErrorCode::ValidationError);
        assert!(run.specs.is_empty());
    }
    let run = remote_sequence(
        "CYCLES",
        true,
        SeqScript::Worker(Device::Cpu, true),
        batch_params(json!({"farm_calibration": "off"})),
    );
    assert!(run.result.is_ok());
    // Not Cycles, the farm off, or a non 8-bit PNG: an error, never a local render.
    for (engine, farm, extra, reason) in [
        ("BLENDER_EEVEE", true, json!({}), "not_cycles"),
        ("CYCLES", false, json!({}), "farm_disabled"),
    ] {
        let run = remote_sequence(
            engine,
            farm,
            SeqScript::Worker(Device::Cpu, true),
            batch_params(extra),
        );
        let error = run.result.unwrap_err();
        assert_eq!(error.details.unwrap()["reason"], reason);
        assert!(run.specs.is_empty() && run.published.is_empty());
    }
    let run = remote_sequence(
        "CYCLES",
        true,
        SeqScript::Worker(Device::Cpu, true),
        batch_params(json!({"farm": "everywhere"})),
    );
    assert_eq!(run.result.unwrap_err().code, ErrorCode::ValidationError);
}

#[test]
fn the_default_sequence_placement_stays_shared() {
    // Large enough to be worth distributing, so only the broker's decline keeps it here.
    let mut params = batch_params(json!({"frame_end": 2, "width": 128, "height": 128}));
    params.as_object_mut().unwrap().remove("farm");
    let run = remote_sequence("CYCLES", true, SeqScript::Decline, params);
    let result = run.result.unwrap();
    assert_eq!(run.specs.len(), 1);
    assert_eq!(run.specs[0].placement, Placement::Shared);
    assert_eq!(run.specs[0].calibration, Calibration::Default);
    // Declined: the ordinary local path rendered both frames here.
    assert_eq!(run.published.len(), 2);
    assert!(result.get("farm").is_none(), "{result}");
    assert_eq!(result["farm_ineligibility"]["reason"], "worker_unavailable");
    assert_eq!(result["device"], "CPU");
}

#[test]
fn a_remote_batch_preflight_refuses_only_grant_and_broker_reasons() {
    // Worker states in the 1 Hz snapshot are stale: the broker judges them.
    for stale in ["worker_offline", "worker_busy", "no_sandbox"] {
        let run = remote_sequence(
            "CYCLES",
            true,
            SeqScript::Snapshot(stale),
            batch_params(json!({})),
        );
        assert_eq!(run.specs.len(), 1, "{stale} was refused before the broker");
        assert!(run.result.is_ok(), "{stale}");
        assert_eq!(run.published.len(), 3);
    }
    // No worker can change these: refused before the scene is sealed or sent.
    for fatal in [
        "session_not_granted",
        "broker_offline",
        "broker_unavailable",
        "stale_broker",
    ] {
        let run = remote_sequence(
            "CYCLES",
            true,
            SeqScript::Snapshot(fatal),
            batch_params(json!({})),
        );
        assert!(run.specs.is_empty(), "{fatal}");
        assert!(run.published.is_empty());
        assert_eq!(run.result.unwrap_err().details.unwrap()["reason"], fatal);
    }
}
