//! Farm plan: the injected render-lane client and the normalized intent for farm units
//! (PLAN §6–§8).
//!
//! A daemon actor (or a renderer) installs a [`FarmClient`] on the thread that runs render
//! handlers. Nothing here touches Blender, the network or the filesystem: the handler decides
//! what is eligible, [`crate::render_export`] seals the scene and the client schedules the
//! units. A process that never installs a client, or whose `config.farm` is off, renders exactly
//! as before.
//!
//! Progress belongs to the client: it publishes the run's aggregate `JobScope::record_frame`
//! from verified commits. The local lane renders through the farm primitive, whose frame
//! callback keeps frame timing and cancellation but never publishes a 1-of-1 partial slice.

use ba_protocol::farm::{Device, FarmClient, Outcome, Product, Recipe, RenderLane, RunSpec};
use ba_protocol::{CommandError, ErrorCode};
use std::cell::RefCell;
use std::rc::Rc;

thread_local! {
    /// The farm client of the thread running render handlers.
    static CLIENT: RefCell<Option<Rc<dyn FarmClient>>> = const { RefCell::new(None) };
}

/// Install (or remove, with `None`) the farm client of the calling thread.
///
/// The daemon actor calls it for an eligible session; a renderer calls it on its own render
/// thread. The client is used only on this thread, where the Blender main thread renders, so it
/// need not be `Send`.
pub fn install(client: Option<Box<dyn FarmClient>>) {
    CLIENT.with(|slot| *slot.borrow_mut() = client.map(Rc::from));
}

fn client() -> Option<Rc<dyn FarmClient>> {
    CLIENT.with(|slot| slot.borrow().clone())
}

/// Run `f` with this thread's client, if one is installed.
pub fn with_client<R>(f: impl FnOnce(&dyn FarmClient) -> R) -> Option<R> {
    client().map(|client| f(&*client))
}

/// Whether `session` may use the farm right now: a client is installed and reports the session
/// eligible. Cheap: it never starts a broker or exports a scene.
pub fn available(session: &str) -> bool {
    with_client(|client| client.available(session)).unwrap_or(false)
}

/// The activation bit is the first check, before even accessing the
/// thread-local client, cloning the session name or preparing a scene.
#[inline]
pub fn active(config: &ba_protocol::BaConfig, session: &str) -> bool {
    config.farm && available(session)
}

/// Record that a unit of `session` stayed on the ordinary local path for `reason` (a closed,
/// filename-free reason code the client owns).
pub fn local_only(session: &str, reason: &'static str) {
    with_client(|client| client.local_only(session, reason));
}

/// Start `spec` for the sealed `scene`, letting the client lease this thread's lane.
pub fn run(
    spec: &RunSpec,
    scene: &[u8],
    lane: &mut dyn RenderLane,
) -> Result<Outcome, CommandError> {
    let Some(client) = client() else {
        return Err(CommandError::new(
            ErrorCode::InternalError,
            "The farm client is not installed on this thread",
        )
        .with_hint("Render locally, or start the daemon with the farm role enabled."));
    };
    client.run(spec, scene, lane)
}

/// The normalized recipe for effective render settings, or `None` when they cannot be described
/// (a size, percentage or sample count Blender would not render); the caller then renders locally.
pub fn recipe(
    product: Product,
    device: Device,
    width: i32,
    height: i32,
    percentage: i32,
    samples: i32,
) -> Option<Recipe> {
    let recipe = Recipe {
        product,
        device,
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
        percentage: u32::try_from(percentage).ok()?,
        samples: u32::try_from(samples).ok()?,
    };
    recipe.dimensions()?;
    Some(recipe)
}

/// Check that `png` decodes and has exactly the pixels `dims` names: a unit is staged only after.
pub fn checked_png(png: &[u8], [width, height]: [u32; 2]) -> Result<(), String> {
    let (w, h, _) = ba_imaging::decode_rgba8(png)?;
    if (w, h) != (width, height) {
        return Err(format!(
            "the farm returned a {w}x{h} image, expected {width}x{height}"
        ));
    }
    Ok(())
}

/// Actionable warning for a farm-eligible render that the farm declined or could not take.
pub fn local_warning(reason: &str) -> String {
    format!(
        "Rendered locally: the farm did not take this run ({reason}). These frames are the \
         ordinary local render; `ba status` shows the farm's workers and why they yielded."
    )
}

/// Actionable warning for a render class the farm deliberately leaves local.
pub fn skip_warning(reason: &str) -> String {
    let why = match reason {
        "preview" => {
            "preview presets stay local; pass preset scene to distribute the full-quality tiles"
        }
        "warmup" => "a warm-up render stays local; drop warmup to distribute the tiles",
        "cameras" => {
            "a per-camera sheet stays local, because each cell renders through its own camera"
        }
        "overrides" => {
            "a still with per-call overrides (engine, camera, view, film_transparent, bloom, \
             device or simplify_subdiv) stays local; set them on the scene to render remotely"
        }
        "auto_camera" => {
            "the scene has no active camera, so the still stays local; set scene.camera to \
             render remotely"
        }
        "edit_buffers" => {
            "an object is in a mode whose unsaved buffers cannot be sealed; switch to Object \
             mode to render remotely"
        }
        "not_cycles" => {
            "only Cycles renders are distributed; render with engine CYCLES for the farm"
        }
        "png_settings" => "farm sequences and stills require 8-bit RGB or RGBA PNG output",
        "multiview" => "multiview renders stay local; render one view at a time",
        "border" => "a render border stays local; disable the border to distribute the frames",
        "single_frame" => "a one-frame sequence is one unit, so it renders here",
        "small" => "small renders stay local, where transferring them costs more than the render",
        "settings" => "the effective render settings cannot be described as a farm recipe",
        "unknown_device" => "the Cycles compute backend could not be identified",
        _ => return local_warning(reason),
    };
    format!("Rendered locally: {why}. `ba status` shows the farm's workers and why they yielded.")
}

/// What to do when an explicitly remote-only render (`render.sequence --farm remote`) could
/// not run on a worker. Nothing renders locally in that mode, so each reason names its fix.
pub fn remote_hint(reason: &str) -> &'static str {
    match reason {
        "farm_disabled" => {
            "Turn the farm on for this session (config farm), or omit --farm remote."
        }
        "session_not_granted" => {
            "Grant this session to the worker with `ba --session <name> worker host <worker-id>`."
        }
        "broker_offline" | "broker_unavailable" | "stale_broker" | "broker_upgrading" => {
            "Check `ba status`: the home farm broker must be running and current, then retry."
        }
        "broker_refused" => {
            "The broker closed before accepting the batch: restart it if it predates remote \
             batches (`ba status` shows a stale build), and check the session grant."
        }
        "abi_mismatch" => "Restart the farm broker so it matches this build, then retry.",
        "worker_offline" => {
            "Start the paired worker (`ba worker join`) and wait for `idle` in `ba status`."
        }
        "worker_busy" | "local_priority" | "remote_timeout" => {
            "The worker is busy or yielded to local work. Wait for `idle` in `ba status` and retry."
        }
        "no_compatible_worker" => {
            "No paired worker matches this build and Cycles device class. Update both machines, \
             or enable the mixed-profile policy for different GPU backends."
        }
        "no_sandbox" | "cache_full" | "worker_quota" | "insufficient_disk" => {
            "The worker cannot contain or stage this scene. See `ba status` farm.workers[].reason."
        }
        "worker_revoked" | "revoked" => "The worker was revoked; pair it again before retrying.",
        "worker_unavailable" => {
            "No granted, compatible worker could take the batch. Check `ba status` for an \
             idle worker and this session's grant, then retry."
        }
        "relay_budget" => {
            "The worker declined: its relay traffic budget is spent. Connect the machines \
             directly (not through the relay; `ba status` shows each worker's path), then retry."
        }
        "worker_render_failed" | "invalid_result" | "attempt_limit" | "worker_timeout" => {
            "The worker failed a frame. Check the worker's log, then retry; nothing was published."
        }
        "session_closed" => "The session closed during the render; reopen it and retry.",
        _ => "Fix the scene or settings named by the reason, or render without --farm remote.",
    }
}

/// Actionable warning for a scene that cannot be sealed exactly for a worker.
pub fn export_warning(reason: &str) -> String {
    let next =
        export_hint(reason).unwrap_or("Check scene.validate and the farm eligibility rules.");
    format!("Rendered locally: scene export refused ({reason}). {next}")
}

/// The fix for a scene the exporter refused to seal, or None for another reason.
pub fn export_hint(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "asset_outside_root" | "missing_data" => "Resolve missing assets and pack external inputs.",
        "simulation" | "cache" => {
            "Convert simulations to self-contained geometry or render locally."
        }
        "dirty_image" => "Save and pack edited images.",
        "scene_action" => "Scene-level animation is not portable; render locally.",
        "fluid_staging_limit" => {
            "A fluid file or frame exceeds worker scratch capacity. Reduce the sample size or simultaneous volume tracks."
        }
        "too_large" => "The exact copy exceeds the 64 GiB wire envelope.",
        "exact_save_failed" | "export_open_failed" | "export_map_failed" => {
            "Check the session scratch directory and free space."
        }
        "media" | "vse" | "library_override" | "compositor_output" | "external_osl"
        | "live_result" | "process_state" | "render_running" | "empty_export" | "scene_changed"
        | "unverified_digest" | "engine" | "local_only" => {
            "Check scene.validate and the farm eligibility rules."
        }
        _ => return None,
    })
}

#[test]
fn every_batch_stop_reason_has_its_own_fix() {
    let fallback = remote_hint("something_new");
    for reason in [
        "worker_unavailable",
        "worker_revoked",
        "revoked",
        "relay_budget",
        "worker_offline",
        "local_priority",
        "remote_timeout",
        "invalid_result",
        "attempt_limit",
        "session_closed",
        "broker_refused",
        "broker_upgrading",
        "no_compatible_worker",
        "session_not_granted",
        "no_sandbox",
        "cache_full",
        "worker_quota",
    ] {
        assert_ne!(remote_hint(reason), fallback, "{reason}");
    }
    assert_eq!(remote_hint("revoked"), remote_hint("worker_revoked"));
}
