//! Self-contained exact export for the render farm.
//!
//! The farm only ever runs a scene that the home actor can hand over as one
//! immutable exact copy. This module answers two questions and writes nothing
//! to the live scene:
//!
//! - [`eligible`] / [`eligible_in_root`]: can the scene be exported at all?
//!   The check is read-only RNA and never opens, stats or copies an external
//!   file. It fails closed for every dependency or scene feature the isolated
//!   child cannot be proved to reproduce, in particular external assets
//!   ([`ASSET_OUTSIDE_ROOT`]) and non-portable scene state ([`LOCAL_ONLY`]).
//! - [`seal`]: take the exact, uncompressed copy the worker will open and
//!   return its bytes. The live scene, filepath, dirty flag, frame, camera and
//!   render settings are left exactly as they were, and the exact-save staging
//!   name is a private scratch name, never an output destination. Output
//!   names are not an input to, or part of, this API: only the actor knows
//!   where frames, movies and references will be written.
//!
//! The accepted subset is deliberately small: a Cycles scene whose images are
//! packed or cleanly generated, whose other dependencies are packed, whose
//! objects are in Object/Pose mode, with no library overrides, no
//! simulation or bake caches, no sequencer, no external OSL or IES, no
//! compositor File Output, and only simple (non-Python) drivers. A stale
//! Render Result/Viewer image is allowed only while nothing references it,
//! which is what makes the next frame of a repeated sequence exportable.
//!
//! Both functions require the engine's thread: [`blender_sys::BlenderEngine`]
//! is neither `Send` nor `Sync`, so safe Rust cannot move the borrow to another
//! thread, and every shim call here is a main-thread read only.
#![cfg(feature = "farm")]

use crate::eligibility::Rna;
use blender_sys::{BlenderEngine, rna};
use std::path::{Component, Path, PathBuf};

pub mod fluids;

/// Biggest exact copy the broker accepts. A larger scene keeps the ordinary
/// local path; it is never truncated or split.
pub const MAX_EXPORT_BYTES: u64 = ba_protocol::farm::MAX_SCENE_BYTES;

fn export_size(len: u64) -> Result<(), &'static str> {
    if len == 0 {
        return Err(EMPTY_EXPORT);
    }
    if len > MAX_EXPORT_BYTES {
        return Err(TOO_LARGE);
    }
    Ok(())
}

/// A dependency lives outside every authorized input root. For the home this
/// is the default for every external file: a root is never inferred from a
/// scene path.
pub const ASSET_OUTSIDE_ROOT: &str = "asset_outside_root";
/// Scene state that cannot be reproduced from the exact copy.
pub const LOCAL_ONLY: &str = "local_only";
/// A driver needs Python or is invalid; only simple, valid drivers run.
pub const UNSUPPORTED_DRIVER: &str = "unsupported_driver";
/// OSL is enabled, or a shader script node / external IES is present.
pub const EXTERNAL_OSL: &str = "external_osl";
/// A compositor tree contains a File Output node.
pub const COMPOSITOR_OUTPUT: &str = "compositor_output";
/// Live or baked simulation state.
pub const SIMULATION: &str = "simulation";
/// A point/GN bake or external cache that is not part of the copy.
pub const CACHE: &str = "cache";
/// An object keeps edit buffers the exact copy does not flush.
pub const EDIT_BUFFERS: &str = "edit_buffers";
/// A library override changes the meaning of loaded data.
pub const LIBRARY_OVERRIDE: &str = "library_override";
/// A dependency is absent, empty or has no usable path.
pub const MISSING_DATA: &str = "missing_data";
/// An image carries unsaved pixels that the exact copy does not contain.
pub const DIRTY_IMAGE: &str = "dirty_image";
/// A live Render Result/Viewer image is referenced by the render graph.
pub const LIVE_RESULT: &str = "live_result";
/// Sequence/movie/UDIM or other temporal media, or multiview images.
pub const MEDIA: &str = "media";
/// The scene has sequencer strips.
pub const VSE: &str = "vse";
/// The active renderer is not Cycles.
pub const ENGINE: &str = "engine";
/// A script changed a process-global bpy.app member.
pub const PROCESS_STATE: &str = "process_state";
/// A render is already running on this engine.
pub const RENDER_RUNNING: &str = "render_running";
/// The exact copy exceeds [`MAX_EXPORT_BYTES`].
pub const TOO_LARGE: &str = "too_large";
/// The exact save produced no bytes.
pub const EMPTY_EXPORT: &str = "empty_export";
/// The exact save changed the live scene's identity.
pub const SCENE_CHANGED: &str = "scene_changed";

/// Every reason [`eligible`], [`eligible_in_root`] and [`seal`] can return.
/// This is the closed set a caller may forward to `FarmClient::local_only`.
pub const REASONS: &[&str] = &[
    ASSET_OUTSIDE_ROOT,
    LOCAL_ONLY,
    "exact_save_failed",
    "export_open_failed",
    "export_map_failed",
    "scene_action",
    "unverified_digest",
    UNSUPPORTED_DRIVER,
    EXTERNAL_OSL,
    COMPOSITOR_OUTPUT,
    SIMULATION,
    CACHE,
    EDIT_BUFFERS,
    LIBRARY_OVERRIDE,
    MISSING_DATA,
    DIRTY_IMAGE,
    LIVE_RESULT,
    MEDIA,
    VSE,
    ENGINE,
    PROCESS_STATE,
    RENDER_RUNNING,
    TOO_LARGE,
    EMPTY_EXPORT,
    SCENE_CHANGED,
];

/// The private staging name the exact copy records. It is not an output name:
/// [`seal`] returns bytes and writes no frame or movie.
const SEAL_NAME: &str = ".sealed.blend";

/// Can this scene be sealed for a worker with no authorized input roots?
///
/// This is the home's default policy: a scene is exported only when every
/// dependency is inside the `.blend` (packed) or generated. Any external path
/// is [`ASSET_OUTSIDE_ROOT`], because granting a root is an operator decision
/// and is never inferred from the scene.
pub fn eligible(engine: &BlenderEngine) -> Result<(), &'static str> {
    eligible_rooted(engine, None, &[])
}

/// The same check after a restricted open, when the child's materialized bundle
/// is the only authorized tree. Every external path must resolve, lexically and
/// without following links, inside `root`; a path that escapes it, is relative,
/// or is the filesystem root is [`ASSET_OUTSIDE_ROOT`]. Packed and generated
/// data still pass without a path.
///
/// `root` must be an absolute, non-root directory without `..` components.
/// The child's sandbox remains the enforcement; this is the loader's recheck.
pub fn eligible_in_root(engine: &BlenderEngine, root: &Path) -> Result<(), &'static str> {
    if !narrow_root(root) {
        return Err(ASSET_OUTSIDE_ROOT);
    }
    eligible_rooted(engine, Some(root), &[])
}

fn eligible_rooted(
    engine: &BlenderEngine,
    root: Option<&Path>,
    volumes: &[&str],
) -> Result<(), &'static str> {
    if crate::eligibility::process_state_changed() {
        return Err(PROCESS_STATE);
    }
    if blender_sys::app::is_job_running("RENDER").map_err(|_| LOCAL_ONLY)? {
        return Err(RENDER_RUNNING);
    }
    let blend = PathBuf::from(engine.file_path());
    let mut unused_ocean_paths = scoped(|| inspect(&blend, root, volumes))?;
    if root.is_none() {
        // Follow the typed checks with the shim's live BPath walk. It skips
        // packed data, expands owner-relative paths and catches path fields
        // a new Blender version might add before this adapter knows them.
        let paths = engine.external_paths_json().map_err(|_| LOCAL_ONLY)?;
        let paths: Vec<String> = serde_json::from_str(&paths).map_err(|_| LOCAL_ONLY)?;
        for path in paths {
            // BPath lists the unused bake destination even when Ocean runs
            // procedurally. Consume exactly one occurrence per proven modifier;
            // another reference to the same path still fails closed.
            if let Some(i) = unused_ocean_paths
                .iter()
                .position(|p| p == Path::new(&path))
            {
                unused_ocean_paths.swap_remove(i);
            } else if volumes.is_empty() || !path.to_ascii_lowercase().ends_with(".vdb") {
                return Err(ASSET_OUTSIDE_ROOT);
            }
        }
    }
    Ok(())
}

/// Take one exact copy of the scene and return its bytes.
///
/// `scratch` is an existing private directory owned by the actor. The exact
/// save writes `.sealed.blend` inside a fresh private subdirectory, maps
/// it read-only and removes the staging name; no output, frame or movie is ever
/// written. The copy is uncompressed and byte-for-byte what
/// `BlenderEngine::file_save_exact` writes.
///
/// The live scene is not changed: identity (scene, frame, object count,
/// camera, filepath and the effective render state) is captured before and
/// after, and a difference refuses the export. The bytes must parse as a
/// .blend whose semantic digest contains no point cache, bake or sequencer
/// strip, and must be at most [`MAX_EXPORT_BYTES`].
///
/// The actor thread is required by the `&BlenderEngine` borrow itself. The
/// caller must already have flushed pending depsgraph evaluation (the actor's
/// `eval::flush`) so the copy holds the values the author sees. This function
/// starts no render, reserves no device and writes no output.
pub fn seal(engine: &BlenderEngine, scratch: &Path) -> Result<memmap2::Mmap, &'static str> {
    exact(engine, scratch, &[])
}

/// Expire on access. Don't let an idle renderer pin a multi-GiB staging file.
pub const STILL_SEAL_TTL: std::time::Duration = std::time::Duration::from_secs(600);
const MAX_CACHED_SEAL: usize = 512 << 20;

/// What the renderer process proved about the scene it just loaded or patched, before it ran a
/// frame command: only an equal permit may reuse a cached exact copy.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Permit {
    revision: u64,
    config: String,
    scratch: PathBuf,
}

impl Permit {
    /// None when the config cannot be keyed.
    pub fn new(revision: u64, config: &ba_protocol::BaConfig, scratch: &Path) -> Option<Self> {
        Some(Self {
            revision,
            config: serde_json::to_string(config).ok()?,
            scratch: scratch.to_path_buf(),
        })
    }
}

struct Cached {
    permit: Permit,
    fingerprint: Fingerprint,
    scene: std::sync::Arc<memmap2::Mmap>,
    taken: std::time::Instant,
}

/// The single, bounded exact-copy cache of a GPU renderer process. Disabled by default (the
/// author and every CPU session): only the renderer's `render_lane` arms it, after a checked
/// exact load or an applied patch and before it dispatches a frame command. No pixels.
#[derive(Default)]
pub struct StillSeal {
    permit: Option<Permit>,
    cached: Option<Cached>,
}

impl StillSeal {
    /// Drop the permit and the cached copy.
    pub fn disarm(&mut self) {
        *self = Self::default();
    }

    /// The renderer's whole arming decision for one task, run after the checked exact load or
    /// applied patch and before dispatch. `scene` describes how the scene reached `revision`:
    /// the revision held before this task (`prior`), the patch's change count (None for an exact
    /// load) and whether the scratch is the one the cache was taken in. Anything that is not a
    /// GPU frame with untrusted scripts leaves the cache disabled. Returns whether it armed.
    pub fn arm_task(&mut self, task: &Arming<'_>) -> bool {
        let ok =
            task.frame && !task.trusted && !task.config.cycles_device.eq_ignore_ascii_case("CPU");
        let Some(permit) = ok
            .then(|| Permit::new(task.revision, task.config, task.scratch))
            .flatten()
        else {
            self.disarm();
            return false;
        };
        let unchanged =
            task.same_scratch && task.changes == Some(0) && task.prior == Some(task.revision);
        self.arm(permit, unchanged);
        true
    }

    /// Arm for the task about to run. `unchanged` is true only when the scene was brought to
    /// `next.revision` by an applied patch with zero changes from that same prior revision;
    /// a cached copy survives only then and only for an equal permit.
    pub fn arm(&mut self, next: Permit, unchanged: bool) {
        let keep = unchanged && self.cached.as_ref().is_some_and(|c| c.permit == next);
        if !keep {
            self.cached = None;
        }
        self.permit = Some(next);
    }
}

/// What `render_lane` knows when it arms (see [`StillSeal::arm_task`]).
pub struct Arming<'a> {
    pub frame: bool,
    pub trusted: bool,
    pub config: &'a ba_protocol::BaConfig,
    pub scratch: &'a Path,
    pub same_scratch: bool,
    pub prior: Option<u64>,
    pub revision: u64,
    pub changes: Option<usize>,
}

/// Interior-mutable slot on the session state.
pub type StillCache = std::sync::Mutex<StillSeal>;

/// [`seal`] for a farm still run inside a renderer process, returning the cached exact copy of
/// the immutable frame scene when the renderer armed it (see [`StillSeal`]) with a permit
/// equal to this call's revision-independent state: the same config and scratch, Freestyle
/// scripts untrusted, no running script, a passing live eligibility walk and the same live
/// fingerprint (including `RenderState`). Without a permit, or on any other difference, it
/// takes a fresh exact copy exactly like [`seal`]. Each dispatch still authorizes itself.
pub fn seal_still(
    ctx: &crate::CommandContext<'_>,
) -> Result<std::sync::Arc<memmap2::Mmap>, &'static str> {
    let lock = || {
        ctx.state
            .still_seal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    };
    let fresh = || exact(ctx.engine, &ctx.state.scratch_dir, &[]).map(std::sync::Arc::new);
    let permit = lock().permit.clone();
    let Some(permit) = permit.filter(|p| {
        !ctx.state.freestyle_scripts_trusted
            && !crate::handlers::script::rna_active()
            && Permit::new(p.revision, ctx.config, &ctx.state.scratch_dir).as_ref() == Some(p)
    }) else {
        return fresh();
    };
    // Taking the entry out leaves the cache empty on every failure below.
    let held = lock().cached.take();
    if let Some(entry) = held
        && entry.permit == permit
        && entry.taken.elapsed() < STILL_SEAL_TTL
    {
        eligible_rooted(ctx.engine, None, &[])?;
        if fingerprint(ctx.engine)? == entry.fingerprint {
            let scene = entry.scene.clone();
            lock().cached = Some(entry);
            return Ok(scene);
        }
    }
    let before = fingerprint(ctx.engine)?;
    let scene = fresh()?;
    if scene.len() <= MAX_CACHED_SEAL && fingerprint(ctx.engine)? == before {
        lock().cached = Some(Cached {
            permit,
            fingerprint: before,
            scene: scene.clone(),
            taken: std::time::Instant::now(),
        });
    }
    Ok(scene)
}

fn exact(
    engine: &BlenderEngine,
    scratch: &Path,
    volumes: &[&str],
) -> Result<memmap2::Mmap, &'static str> {
    if !scratch.is_absolute() || scratch.file_name().is_none() {
        return Err(LOCAL_ONLY);
    }
    eligible_rooted(engine, None, volumes)?;
    let before = fingerprint(engine)?;
    let dir = tempfile::tempdir_in(scratch).map_err(|_| "export_open_failed")?;
    let path = dir.path().join(SEAL_NAME);
    let staged = (|| {
        let written = engine
            .file_save_exact(&path)
            .map_err(|_| "exact_save_failed")?;
        export_size(written)?;
        let file = std::fs::File::open(&path).map_err(|_| "export_open_failed")?;
        // SAFETY: the actor exclusively owns this private exact save. The
        // writer is closed, and the staging name is removed before return.
        let bytes = unsafe { memmap2::Mmap::map(&file) }.map_err(|_| "export_map_failed")?;
        if bytes.len() as u64 != written {
            return Err(LOCAL_ONLY);
        }
        Ok(bytes)
    })();
    let _ = std::fs::remove_file(&path);
    let bytes = staged?;
    let after = fingerprint(engine)?;
    if before != after {
        return Err(SCENE_CHANGED);
    }
    // The digest is over the actual bytes, not the live pointers. It must not
    // contain evaluation-history structs (point caches, GN bakes, VSE strips),
    // even if a later eligibility check missed a way to create one.
    crate::blend_digest::producer_digest(&bytes).map_err(|_| "unverified_digest")?;
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Read-only RNA walk
// ---------------------------------------------------------------------------

/// Map an RNA read error to the closed "unverified scene state" reason. An
/// unreadable property never becomes an absent one.
trait Closed<T> {
    fn closed(self) -> Result<T, &'static str>;
}

impl<T> Closed<T> for Result<T, String> {
    fn closed(self) -> Result<T, &'static str> {
        self.map_err(|_| LOCAL_ONLY)
    }
}

fn scoped<T>(f: impl FnOnce() -> Result<T, &'static str>) -> Result<T, &'static str> {
    // Only starting the RNA scope can turn a specific refusal into a
    // generic one. Preserve the walker's closed reason for the local actor.
    crate::mirror::with_scope(|| Ok(f())).map_err(|_| LOCAL_ONLY)?
}

fn inspect(
    blend: &Path,
    root: Option<&Path>,
    volumes: &[&str],
) -> Result<Vec<PathBuf>, &'static str> {
    let data = rna::root(0).map_err(|_| LOCAL_ONLY)?;
    let mut r = Rna::default();
    if r.has_override(data).closed()? {
        return Err(LIBRARY_OVERRIDE);
    }
    check_ids(&mut r, data)?;
    check_libraries(&mut r, data, blend, root)?;
    check_images(&mut r, data, blend, root)?;
    check_media(&mut r, data, blend, root, volumes)?;
    let unused_ocean_paths = check_objects(&mut r, data, blend)?;
    check_scenes(&mut r, data, blend, root)?;
    check_node_trees(&mut r, data, blend, root)?;
    Ok(unused_ocean_paths)
}

/// Drivers and overrides stand behind every ID, including shape keys, data
/// blocks and embedded node trees. A driver is safe only when Blender can
/// evaluate it without Python (`is_simple_expression`) and it is valid.
fn check_ids(r: &mut Rna, data: f64) -> Result<(), &'static str> {
    for collection in r.collection_names(data).closed()? {
        for id in r.items(data, &collection).closed()? {
            check_animation(r, id)?;
        }
    }
    Ok(())
}

fn check_animation(r: &mut Rna, id: f64) -> Result<(), &'static str> {
    let Some(animation) = r.optional_pointer(id, "animation_data").closed()? else {
        return Ok(());
    };
    for curve in r.optional_items(animation, "drivers").closed()? {
        let Some(driver) = r.optional_pointer(curve, "driver").closed()? else {
            continue;
        };
        let kind = r.optional_text(driver, "type").closed()?;
        let simple = r
            .optional_flag(driver, "is_simple_expression")
            .closed()?
            .unwrap_or(false);
        let valid = r
            .optional_flag(driver, "is_valid")
            .closed()?
            .unwrap_or(false);
        if !driver_supported(kind.as_deref(), simple, valid) {
            return Err(UNSUPPORTED_DRIVER);
        }
    }
    Ok(())
}

fn driver_supported(kind: Option<&str>, simple: bool, valid: bool) -> bool {
    if !valid {
        return false;
    }
    match kind {
        // Blender evaluates a simple Python expression without the Python VM;
        // anything else would need the script host or driver_namespace.
        Some("SCRIPTED") | Some("PYTHON") => simple,
        Some(_) => true,
        // An unknown driver type cannot be proven simple.
        None => false,
    }
}

/// Linked `.blend` data brings a second path base and its own dependency graph.
/// A packed library is not enough: its textures can still be external and the
/// home cannot prove their bytes are part of the copy, so it stays local.
fn check_libraries(
    r: &mut Rna,
    data: f64,
    blend: &Path,
    root: Option<&Path>,
) -> Result<(), &'static str> {
    for library in r.items(data, "libraries").closed()? {
        match packed(r, library)? {
            Packed::Present => return Err(LOCAL_ONLY),
            Packed::Empty => return Err(MISSING_DATA),
            Packed::None => {
                library_base(r, library, blend, root)?;
            }
        }
    }
    Ok(())
}

fn library_base(
    r: &mut Rna,
    library: f64,
    blend: &Path,
    root: Option<&Path>,
) -> Result<PathBuf, &'static str> {
    fn walk(
        r: &mut Rna,
        library: f64,
        blend: &Path,
        root: Option<&Path>,
        depth: usize,
    ) -> Result<PathBuf, &'static str> {
        if depth > 64 {
            return Err(LOCAL_ONLY);
        }
        let base = match r.optional_pointer(library, "parent").closed()? {
            Some(parent) => walk(r, parent, blend, root, depth + 1)?,
            None => blend.to_owned(),
        };
        match packed(r, library)? {
            Packed::Present => Err(LOCAL_ONLY),
            Packed::Empty => Err(MISSING_DATA),
            Packed::None => {
                let raw = r.text(library, "filepath").closed()?;
                resolve_checked(&raw, &base, root)
            }
        }
    }
    walk(r, library, blend, root, 0)
}

fn id_base(
    r: &mut Rna,
    id: f64,
    blend: &Path,
    root: Option<&Path>,
) -> Result<PathBuf, &'static str> {
    match r.optional_pointer(id, "library").closed()? {
        Some(library) => library_base(r, library, blend, root),
        None => Ok(blend.to_owned()),
    }
}

/// Packed payload state, for any ID that can carry `packed_file`/`packed_files`.
/// An empty payload is missing data, never a usable immutable source.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Packed {
    None,
    Empty,
    Present,
}

fn packed(r: &mut Rna, owner: f64) -> Result<Packed, &'static str> {
    if let Some(file) = r.optional_pointer(owner, "packed_file").closed()? {
        let size = r.int(file, "size").closed()?.max(0) as u64;
        return Ok(if size == 0 {
            Packed::Empty
        } else {
            Packed::Present
        });
    }
    let files = r.optional_items(owner, "packed_files").closed()?;
    if files.is_empty() {
        return Ok(Packed::None);
    }
    let mut total = 0u64;
    for file in files {
        total = total.saturating_add(r.int(file, "size").closed()?.max(0) as u64);
    }
    Ok(if total == 0 {
        Packed::Empty
    } else {
        Packed::Present
    })
}

/// Home-side advisory for mixed farms. Keep other backends eligible and
/// never depend on a remote worker returning its console or an asset path.
pub fn metal_texture_warnings() -> Vec<String> {
    use crate::handlers::asset::{Handles, rna::R};
    fn inspect() -> Result<Vec<String>, String> {
        let _handles = Handles::acquire()?;
        let mut warnings = Vec::new();
        for image in R::data()?.ptr("images")?.items()? {
            if image.string("source")? == "VIEWER" {
                continue;
            }
            let Ok(size) = image.array("size") else {
                continue;
            };
            if let [width, height] = size[..]
                && width.max(height) > 16384.0
            {
                let name = image.string("name_full")?;
                warnings.push(format!("{name} ({width}x{height}) exceeds Metal 16384 px texture limit; resize to <=16384 px for Mac GPU workers"));
            }
        }
        Ok(warnings)
    }
    inspect().unwrap_or_default()
}

fn check_images(
    r: &mut Rna,
    data: f64,
    blend: &Path,
    root: Option<&Path>,
) -> Result<(), &'static str> {
    for image in r.items(data, "images").closed()? {
        let source = r.text(image, "source").closed()?;
        let kind = r.optional_text(image, "type").closed()?.unwrap_or_default();
        let live = source == "VIEWER" || kind == "RENDER_RESULT" || kind == "COMPOSITING";
        if live {
            // The render overwrites this buffer, so a stale one is harmless as
            // long as nothing in the scene reads it. This is the repeating
            // sequence case: the previous frame's Render Result is left over.
            let users = r.optional_int(image, "users").closed()?.unwrap_or(1);
            if users == 0 {
                continue;
            }
            return Err(LIVE_RESULT);
        }
        if r.flag(image, "is_dirty").closed()? {
            return Err(DIRTY_IMAGE);
        }
        if source == "GENERATED" {
            continue;
        }
        if r.optional_flag(image, "is_multiview")
            .closed()?
            .unwrap_or(false)
        {
            return Err(MEDIA);
        }
        let packed = packed(r, image)?;
        match source.as_str() {
            "TILED" | "SEQUENCE" | "MOVIE" => {
                // A materialized bundle can carry the files, but the first
                // subset refuses temporal/tiled reads even when packed.
                if packed == Packed::None {
                    let base = id_base(r, image, blend, root)?;
                    let raw = r.text(image, "filepath").closed()?;
                    resolve_checked(&raw, &base, root)?;
                }
                return Err(MEDIA);
            }
            "FILE" => match packed {
                Packed::Present => {}
                Packed::Empty => return Err(MISSING_DATA),
                Packed::None => {
                    let base = id_base(r, image, blend, root)?;
                    let raw = r.text(image, "filepath").closed()?;
                    resolve_checked(&raw, &base, root)?;
                }
            },
            // An unknown image source is never guessed to be self-contained.
            _ => return Err(LOCAL_ONLY),
        }
    }
    Ok(())
}

fn check_media(
    r: &mut Rna,
    data: f64,
    blend: &Path,
    root: Option<&Path>,
    volumes: &[&str],
) -> Result<(), &'static str> {
    for font in r.optional_items(data, "fonts").closed()? {
        let raw = r
            .optional_text(font, "filepath")
            .closed()?
            .unwrap_or_default();
        if raw.is_empty() || raw == "<builtin>" {
            continue;
        }
        check_file(r, font, &raw, blend, root)?;
    }
    for sound in r.optional_items(data, "sounds").closed()? {
        let raw = r
            .optional_text(sound, "filepath")
            .closed()?
            .unwrap_or_default();
        check_file(r, sound, &raw, blend, root)?;
    }
    for volume in r.optional_items(data, "volumes").closed()? {
        let raw = r
            .optional_text(volume, "filepath")
            .closed()?
            .unwrap_or_default();
        // An empty path is a procedural volume, not a missing file.
        if raw.is_empty() {
            continue;
        }
        if raw.to_ascii_lowercase().ends_with(".vdb")
            && volumes.contains(&r.text(volume, "name").closed()?.as_str())
            && r.optional_pointer(volume, "library").closed()?.is_none()
        {
            continue;
        }
        let sequence = r
            .optional_flag(volume, "is_sequence")
            .closed()?
            .unwrap_or(false);
        check_file(r, volume, &raw, blend, root)?;
        if sequence {
            return Err(MEDIA);
        }
    }
    if let Some(clip) = r
        .optional_items(data, "movieclips")
        .closed()?
        .into_iter()
        .next()
    {
        let raw = r
            .optional_text(clip, "filepath")
            .closed()?
            .unwrap_or_default();
        if raw.is_empty() {
            return Err(MISSING_DATA);
        }
        if packed(r, clip)? != Packed::Present {
            let base = id_base(r, clip, blend, root)?;
            resolve_checked(&raw, &base, root)?;
        }
        return Err(MEDIA);
    }
    // A cache file is external simulation/cache data by definition.
    if !r.optional_items(data, "cache_files").closed()?.is_empty() {
        return Err(CACHE);
    }
    Ok(())
}

fn check_file(
    r: &mut Rna,
    id: f64,
    raw: &str,
    blend: &Path,
    root: Option<&Path>,
) -> Result<(), &'static str> {
    match packed(r, id)? {
        Packed::Present => Ok(()),
        Packed::Empty => Err(MISSING_DATA),
        Packed::None => {
            let base = id_base(r, id, blend, root)?;
            resolve_checked(raw, &base, root).map(|_| ())
        }
    }
}

fn object_mode_exportable(mode: &str) -> bool {
    matches!(mode, "OBJECT" | "POSE")
}

fn check_objects(r: &mut Rna, data: f64, blend: &Path) -> Result<Vec<PathBuf>, &'static str> {
    let mut unused_ocean_paths = Vec::new();
    for object in r.items(data, "objects").closed()? {
        let mode = r
            .optional_text(object, "mode")
            .closed()?
            .unwrap_or_default();
        // Edit, sculpt and paint modes keep buffers an exact save would have
        // to flush or does not contain. An object/pose scene needs neither, so
        // sealing it changes no live data. Authors in Edit Mode render locally.
        if !object_mode_exportable(&mode) {
            return Err(EDIT_BUFFERS);
        }
        for modifier in r.optional_items(object, "modifiers").closed()? {
            let kind = r.text(modifier, "type").closed()?;
            if kind == "OCEAN" && r.procedural_ocean(modifier).closed()? {
                let path = r.text(modifier, "filepath").closed()?;
                if let Some(path) = crate::render_inputs::resolve_export_path(&path, blend) {
                    unused_ocean_paths.push(path);
                }
                continue;
            }
            if crate::eligibility::is_simulation_modifier(&kind) {
                return Err(SIMULATION);
            }
            if kind == "NODES" && !r.optional_items(modifier, "bakes").closed()?.is_empty() {
                return Err(CACHE);
            }
        }
        if !r
            .optional_items(object, "particle_systems")
            .closed()?
            .is_empty()
        {
            return Err(SIMULATION);
        }
    }
    Ok(unused_ocean_paths)
}

fn check_scenes(
    r: &mut Rna,
    data: f64,
    blend: &Path,
    root: Option<&Path>,
) -> Result<(), &'static str> {
    for scene in r.items(data, "scenes").closed()? {
        // Per-frame overrides on the Scene itself can change dimensions,
        // samples and device between a seal and evaluation. Object and pose
        // animation remain eligible; scene settings need a recipe table.
        if let Some(animation) = r.optional_pointer(scene, "animation_data").closed()?
            && (r.optional_pointer(animation, "action").closed()?.is_some()
                || !r.optional_items(animation, "drivers").closed()?.is_empty()
                || !r
                    .optional_items(animation, "nla_tracks")
                    .closed()?
                    .is_empty())
        {
            return Err("scene_action");
        }
        let Some(render) = r.optional_pointer(scene, "render").closed()? else {
            return Err(LOCAL_ONLY);
        };
        if r.text(render, "engine").closed()? != "CYCLES" {
            return Err(ENGINE);
        }
        if r.optional_flag(render, "use_freestyle")
            .closed()?
            .unwrap_or(false)
        {
            return Err(LOCAL_ONLY);
        }
        if let Some(cycles) = r.optional_pointer(scene, "cycles").closed()?
            && r.optional_flag(cycles, "shading_system")
                .closed()?
                .unwrap_or(false)
        {
            return Err(EXTERNAL_OSL);
        }
        if r.optional_pointer(scene, "rigidbody_world")
            .closed()?
            .is_some()
        {
            return Err(SIMULATION);
        }
        if let Some(editor) = r.optional_pointer(scene, "sequence_editor").closed()?
            && !r.optional_items(editor, "strips").closed()?.is_empty()
        {
            return Err(VSE);
        }
        let base = id_base(r, scene, blend, root)?;
        for effect in r.optional_items(scene, "compositor_effects").closed()? {
            if let Some(group) = r.optional_pointer(effect, "node_group").closed()? {
                check_tree(r, group, &base, root)?;
            }
        }
        if let Some(group) = r
            .optional_pointer(scene, "compositing_node_group")
            .closed()?
        {
            check_tree(r, group, &base, root)?;
        }
        // Older files keep the compositor in scene.node_tree.
        if let Some(tree) = r.optional_pointer(scene, "node_tree").closed()? {
            check_tree(r, tree, &base, root)?;
        }
    }
    Ok(())
}

fn check_node_trees(
    r: &mut Rna,
    data: f64,
    blend: &Path,
    root: Option<&Path>,
) -> Result<(), &'static str> {
    for group in r.optional_items(data, "node_groups").closed()? {
        let base = id_base(r, group, blend, root)?;
        check_tree(r, group, &base, root)?;
    }
    for collection in ["materials", "worlds", "lights"] {
        for id in r.optional_items(data, collection).closed()? {
            if !r.flag(id, "use_nodes").closed()? {
                continue;
            }
            let Some(tree) = r.optional_pointer(id, "node_tree").closed()? else {
                continue;
            };
            let base = id_base(r, id, blend, root)?;
            check_tree(r, tree, &base, root)?;
        }
    }
    Ok(())
}

fn check_tree(
    r: &mut Rna,
    tree: f64,
    base: &Path,
    root: Option<&Path>,
) -> Result<(), &'static str> {
    check_animation(r, tree)?;
    for node in r.optional_items(tree, "nodes").closed()? {
        let kind = r.text(node, "bl_idname").closed()?;
        if kind == "CompositorNodeOutputFile" {
            return Err(COMPOSITOR_OUTPUT);
        }
        if kind == "ShaderNodeScript" {
            return Err(EXTERNAL_OSL);
        }
        if crate::eligibility::is_simulation_node(&kind) {
            return Err(SIMULATION);
        }
        if kind == "ShaderNodeTexIES" {
            let raw = r
                .optional_text(node, "filepath")
                .closed()?
                .unwrap_or_default();
            if !raw.is_empty() {
                resolve_checked(&raw, base, root)?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Paths, without touching the filesystem
// ---------------------------------------------------------------------------

/// Resolve a dependency name against its owner's base and require it inside
/// the authorized root. Nothing is statted, canonicalized or opened; the
/// lexical result is the check, and OS isolation remains the backstop.
pub fn resolve_checked(
    raw: &str,
    base: &Path,
    root: Option<&Path>,
) -> Result<PathBuf, &'static str> {
    let Some(path) = crate::render_inputs::resolve_export_path(raw, base) else {
        return Err(MISSING_DATA);
    };
    if !path.is_absolute() {
        return Err(ASSET_OUTSIDE_ROOT);
    }
    let Some(root) = root else {
        return Err(ASSET_OUTSIDE_ROOT);
    };
    if narrow_root(root) && path.starts_with(root) {
        Ok(path)
    } else {
        Err(ASSET_OUTSIDE_ROOT)
    }
}

/// A root that is only the filesystem root would authorize everything. The
/// child passes the per-job materialized input tree, never `/` or a drive.
fn narrow_root(root: &Path) -> bool {
    root.is_absolute()
        && root.parent().is_some()
        && !root
            .components()
            .any(|part| matches!(part, Component::ParentDir))
}

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
struct Fingerprint {
    filepath: String,
    scene: String,
    frame: i64,
    objects: i64,
    camera: Option<String>,
    render: crate::mirror::RenderState,
}

fn fingerprint(engine: &BlenderEngine) -> Result<Fingerprint, &'static str> {
    let filepath = engine.file_path();
    let render = crate::mirror::RenderState::capture(engine);
    let (scene, frame, objects, camera) = scoped(|| {
        let data = rna::root(0).map_err(|_| LOCAL_ONLY)?;
        let context = rna::root(1).map_err(|_| LOCAL_ONLY)?;
        let mut r = Rna::default();
        let scene = r.pointer(context, "scene").closed()?.ok_or(LOCAL_ONLY)?;
        let name = r.text(scene, "name").closed()?;
        let frame = r.int(scene, "frame_current").closed()?;
        let objects = r.items(data, "objects").closed()?.len() as i64;
        let camera = match r.pointer(scene, "camera").closed()? {
            Some(camera) => Some(r.text(camera, "name").closed()?),
            None => None,
        };
        Ok((name, frame, objects, camera))
    })?;
    Ok(Fingerprint {
        filepath,
        scene,
        frame,
        objects,
        camera,
        render,
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_a_closed_unique_set() {
        let mut seen = std::collections::BTreeSet::new();
        for reason in REASONS {
            assert!(!reason.is_empty());
            assert!(
                reason.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "not a closed machine reason: {reason}"
            );
            assert!(seen.insert(*reason), "duplicate reason: {reason}");
        }
        assert!(seen.contains(ASSET_OUTSIDE_ROOT));
        assert!(seen.contains(LOCAL_ONLY));
    }

    #[test]
    fn export_size_is_bounded_and_nonempty() {
        assert_eq!(export_size(0), Err(EMPTY_EXPORT));
        assert_eq!(export_size(1), Ok(()));
        assert_eq!(export_size(2_801_826_229), Ok(()));
        assert_eq!(export_size(17 << 30), Ok(()));
        assert_eq!(export_size(MAX_EXPORT_BYTES), Ok(()));
        assert_eq!(export_size(MAX_EXPORT_BYTES + 1), Err(TOO_LARGE));
    }

    #[test]
    fn an_exportable_object_has_no_unsaved_edit_buffers() {
        assert!(object_mode_exportable("OBJECT"));
        assert!(object_mode_exportable("POSE"));
        for mode in [
            "EDIT",
            "EDIT_MESH",
            "SCULPT",
            "VERTEX_PAINT",
            "WEIGHT_PAINT",
            "TEXTURE_PAINT",
            "PARTICLE_EDIT",
            "",
        ] {
            assert!(!object_mode_exportable(mode), "{mode} must stay local");
        }
    }

    #[test]
    fn only_simple_valid_drivers_pass() {
        assert!(driver_supported(Some("AVERAGE"), false, true));
        assert!(driver_supported(Some("SUM"), false, true));
        assert!(driver_supported(Some("SCRIPTED"), true, true));
        assert!(!driver_supported(Some("SCRIPTED"), false, true));
        assert!(!driver_supported(Some("SCRIPTED"), true, false));
        assert!(!driver_supported(Some("AVERAGE"), true, false));
        assert!(!driver_supported(None, true, true));
    }

    #[cfg(unix)]
    #[test]
    fn a_narrow_root_is_not_the_filesystem_root() {
        assert!(narrow_root(Path::new("/sandbox/in")));
        assert!(!narrow_root(Path::new("/")));
        assert!(!narrow_root(Path::new("relative/in")));
        assert!(!narrow_root(Path::new("/sandbox/../in")));
        // `.` is lexically the same path and is harmless.
        assert!(narrow_root(Path::new("/sandbox/./in")));
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_drive_root_is_not_a_narrow_root() {
        assert!(narrow_root(Path::new("C:\\sandbox\\in")));
        assert!(!narrow_root(Path::new("C:\\")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_stay_inside_the_authorized_root() {
        let root = Path::new("C:\\sandbox\\in");
        let base = Path::new("C:\\sandbox\\in\\b0\\main.blend");
        assert_eq!(
            resolve_checked("C:\\sandbox\\in\\a7\\x.exr", base, Some(root)),
            Ok(PathBuf::from("C:\\sandbox\\in\\a7\\x.exr"))
        );
        assert_eq!(
            resolve_checked("C:\\sandbox\\out\\x.exr", base, Some(root)),
            Err(ASSET_OUTSIDE_ROOT)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_path_must_resolve_inside_the_authorized_root() {
        let root = Path::new("/sandbox/in");
        let base = Path::new("/sandbox/in/b0/main.blend");
        assert_eq!(
            resolve_checked("/sandbox/in/a7/x.exr", base, Some(root)),
            Ok(PathBuf::from("/sandbox/in/a7/x.exr"))
        );
        assert_eq!(
            resolve_checked("//tex/x.exr", base, Some(root)),
            Ok(PathBuf::from("/sandbox/in/b0/tex/x.exr"))
        );
        assert_eq!(
            resolve_checked("/sandbox/out/x.exr", base, Some(root)),
            Err(ASSET_OUTSIDE_ROOT)
        );
        assert_eq!(
            resolve_checked("/sandbox/in/../out/x.exr", base, Some(root)),
            Err(ASSET_OUTSIDE_ROOT)
        );
        assert_eq!(
            resolve_checked("/sandbox/in-old/x.exr", base, Some(root)),
            Err(ASSET_OUTSIDE_ROOT)
        );
        assert_eq!(
            resolve_checked("relative.exr", base, Some(root)),
            Err(ASSET_OUTSIDE_ROOT)
        );
        assert_eq!(
            resolve_checked("/sandbox/in/x.exr", base, None),
            Err(ASSET_OUTSIDE_ROOT)
        );
        assert_eq!(resolve_checked("", base, Some(root)), Err(MISSING_DATA));
    }
}
