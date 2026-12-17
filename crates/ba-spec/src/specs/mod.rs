pub mod asset;
pub mod bake;
pub mod bulk;
pub mod config;
pub mod image;
pub mod jobs;
pub mod mesh;
pub mod render;
pub mod scene;
pub mod schema;
pub mod script;
pub mod session;
pub mod snapshot;
pub mod spatial;
pub mod texture;

use crate::job_options;
use crate::schema::CommandSpec;

/// Fast single-command lookup that constructs only the matching module's specs
/// instead of allocating all 35 command schemas on every CLI invocation.
pub fn find_spec(name: &str) -> Option<CommandSpec> {
    let prefix = name.split('.').next()?;
    let candidates: Vec<CommandSpec> = match prefix {
        "session" => session::specs(),
        "snapshot" => snapshot::specs(),
        // Avoid building unrelated camera and scene schemas for
        // diagnostics, but apply the common job envelope below.
        "scene" if name == "scene.lint" => vec![spatial::lint_spec()],
        "spatial" => vec![spatial::clearance_spec(), spatial::section_spec()],
        "scene" => {
            let mut all = scene::specs();
            all.extend(spatial::specs());
            all
        }
        "camera" => spatial::specs(),
        "config" => config::specs(),
        "job" => jobs::specs(),
        "mesh" => mesh::specs(),
        "render" => render::specs(),
        "bake" => bake::specs(),
        "asset" => asset::specs(),
        "export" => vec![asset::glb()],
        "image" => image::specs(),
        "texture" => texture::specs(),
        "schema" => schema::specs(),
        "script" => script::specs(),
        _ => return None,
    };
    candidates
        .into_iter()
        .find(|s| s.name == name)
        .map(with_render_status)
        .map(job_options::merge_into)
}

/// script.run's functions with an argument schema (bulk.*): described like commands, never
/// dispatched as one.
pub fn script_functions() -> Vec<CommandSpec> {
    bulk::specs()
}

pub fn all_specs() -> Vec<CommandSpec> {
    let mut out = Vec::new();
    out.extend(session::specs());
    out.extend(snapshot::specs());
    out.extend(scene::specs());
    out.extend(config::specs());
    out.extend(jobs::specs());
    out.extend(mesh::specs());
    out.extend(render::specs());
    out.extend(bake::specs());
    out.extend(asset::specs());
    out.push(asset::glb());
    out.extend(image::specs());
    out.extend(schema::specs());
    out.extend(script::specs());
    out.extend(spatial::specs());
    out.extend(texture::specs());
    out.into_iter()
        .map(with_render_status)
        .map(job_options::merge_into)
        .collect()
}

/// Commands that can take a GPU slot for rendering or a fluid solve (see
/// `ba_commands::handlers::gpu`).
pub const GPU_SLOT_COMMANDS: &[&str] = &[
    "render.frame",
    "render.contact_sheet",
    "render.sequence",
    "bake.physics",
    "script.run",
];

/// Add the optional renderer fields on just the commands that can return them.
fn with_render_status(mut spec: CommandSpec) -> CommandSpec {
    let inspect = matches!(
        spec.name.as_str(),
        "session.open" | "session.reset" | "session.save" | "snapshot.restore" | "asset.load"
    );
    if !inspect && !GPU_SLOT_COMMANDS.contains(&spec.name.as_str()) {
        return spec;
    }
    // The top-level properties, or each oneOf branch's.
    let schema = &mut spec.result_schema;
    let branches: Vec<&mut serde_json::Value> = match schema.get("oneOf") {
        Some(_) => schema["oneOf"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .collect(),
        None => vec![schema],
    };
    for branch in branches {
        let Some(props) = branch
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        if inspect {
            props.insert("render_input_error".into(),serde_json::json!({"type":"string","description":"Input inspection failed. Editing succeeded but GPU rendering is unavailable."}));
            continue;
        }
        if matches!(
            spec.name.as_str(),
            "render.frame" | "render.contact_sheet" | "render.sequence"
        ) {
            props.insert("farm_ineligibility".into(), serde_json::json!({
                "type":"object",
                "description":"Why the farm could not delegate this render. Byte counts describe the worker quota or disk preflight.",
                "properties": {
                    "reason":{"type":"string"},
                    "worker":{"type":"string"},
                    "required_bytes":{"type":"integer","minimum":0},
                    "available_bytes":{"type":"integer","minimum":0},
                    "missing_bytes":{"type":"integer","minimum":0},
                    "estimated_worker_s":{"type":"number","minimum":0},
                    "remaining_local_s":{"type":"number","minimum":0},
                    "mae_milli":{"type":"integer","minimum":0},
                    "p99_99":{"type":"integer","minimum":0,"maximum":255},
                    "outliers_gt32":{"type":"integer","minimum":0},
                    "max":{"type":"integer","minimum":0}
                },
                "required":["reason"],
                "additionalProperties":false
            }));
        }
        if matches!(
            spec.name.as_str(),
            "render.frame" | "render.sequence" | "render.contact_sheet"
        ) {
            props.insert("device_fallback_reason".into(), serde_json::json!({"type":"string","description":"Why Cycles AUTO used CPU, also included in warnings."}));
        }
        if spec.name == "render.sequence" {
            props.insert("frame_reuse".into(), serde_json::json!({
                "type":"object",
                "description":"Whether persistent frame reuse was eligible, and the first reason it was disabled.",
                "properties":{"enabled":{"type":"boolean"},"reason":{"type":["string","null"]}},
                "required":["enabled","reason"],
                "additionalProperties":false
            }));
        }
        props.insert(
            "kernel_compile_ms".into(),
            serde_json::json!({"type":"number", "description":"Wait for initial Cycles GPU kernel compilation, only when nonzero. Excluded from script.run timeout_ms."}),
        );
        props.insert(
            "gpu_wait_ms".into(),
            serde_json::json!({
                "type": "number",
                "description": "Time queued for a GPU slot and free VRAM. Excludes renderer startup, residency wait and scene sync. Absent without slot admission."
            }),
        );
        props.insert(
            "gpu_slot".into(),
            serde_json::json!({
                "type": "object",
                "description": "The GPU slot held while rendering, released when the call returned. Present with gpu_wait_ms.",
                "properties": {
                    "slot": {"type": "integer", "minimum": 1, "description": "1-based slot number."},
                    "slots": {"type": "integer", "minimum": 1, "description": "config.gpu_slots."},
                    "lock": {"type": "string", "description": "Slot lock file ('<gpu_slot_prefix>-<slot>.lock')."},
                    "waited_for": {"type": ["string", "null"], "enum": ["slot", "vram", null], "description": "What it queued for last. slot: all slots taken. vram: free VRAM below gpu_min_free_mib. null: granted at once."},
                    "min_free_mib": {"type": "integer", "description": "config.gpu_min_free_mib."},
                    "free_vram_mib": {"type": ["integer", "null"], "description": "Free VRAM of the card when the slot was granted; null when not checked."},
                    "reserved_mib": {"type": ["integer", "null"], "description": "VRAM this render reserved: the session's expected peak minus what it already held. null when not checked."},
                    "others_reserved_mib": {"type": ["integer", "null"], "description": "VRAM the other running renders still had reserved when this one was admitted. null when not checked."},
                    "vram_check": {"type": "string", "enum": ["off", "ok", "unknown"], "description": "off: gpu_min_free_mib is 0. ok: free VRAM reached it. unknown: VRAM not measurable on this machine, so not checked."},
                    "warnings": {"type": "array", "items": {"type": "object"}, "description": "VRAM_UNKNOWN once per daemon when gpu_min_free_mib is set but VRAM cannot be measured."}
                },
                "required": ["slot", "slots", "lock", "waited_for", "min_free_mib", "free_vram_mib", "reserved_mib", "others_reserved_mib", "vram_check", "warnings"],
                "additionalProperties": false
            }),
        );
    }
    spec
}
