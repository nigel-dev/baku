//! Render command specs: configure, fast preview modes, stills, contact sheets and
//! frame sequences.
//!
//! Handler contract (RS-11): previews use `ba_render_frame`; contact sheets and
//! sequences use ONE `ba_render_anim` call per chunk (never one render per frame) and
//! tile/label pixels with pure-Rust `ba-imaging`. Temporary render overrides are always
//! restored. `eevee_fast` must only toggle `use_simplify`/`simplify_subdiv` and must
//! never touch `use_shadows` or `use_raytracing` (that forces a shader recompile).

use crate::schema::{CommandExample, CommandPlane, CommandSpec};
use serde_json::{Value, json};

/// A timeline-marker shot (the frames a marker's camera renders).
fn shot() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": {"type": "string", "description": "Name of the marker that starts the shot."},
            "index": {"type": "integer", "description": "Marker's index in scene.timeline_markers."},
            "marker_frame": {"type": "integer", "description": "Marker's frame; may lie before frame_start."},
            "frame_start": {"type": "integer", "description": "First frame of the shot inside the range."},
            "frame_end": {"type": "integer", "description": "Last frame of the shot inside the range."},
            "frame_count": {"type": "integer"},
            "camera": {"type": "string", "description": "Camera object these frames render from."}
        },
        "required": ["name", "index", "marker_frame", "frame_start", "frame_end", "frame_count", "camera"],
        "additionalProperties": false
    })
}

fn shot_schema() -> Value {
    shot()
}

/// Pixel luminance statistics computed by `ba-imaging`.
fn stats_schema() -> Value {
    json!({
        "type": "object",
        "description": "Pixel luminance statistics computed from the written image.",
        "properties": {
            "width": {"type": "integer"},
            "height": {"type": "integer"},
            "mean_luma": {"type": "number", "description": "Mean luminance, 0..1."},
            "min_luma": {"type": "number", "description": "Minimum luminance, 0..1."},
            "max_luma": {"type": "number", "description": "Maximum luminance, 0..1."},
            "std_luma": {"type": "number", "description": "Luminance standard deviation."},
            "clipped_pct": {"type": "number", "description": "Percentage of pixels at or above full white."},
            "is_blank": {
                "type": "boolean",
                "description": "True when the frame is essentially black or uniform."
            }
        },
        "required": ["width", "height", "mean_luma", "min_luma", "max_luma", "std_luma", "clipped_pct", "is_blank"],
        "additionalProperties": false
    })
}

/// Result schema of render.frame, plus the command's own `extra`
/// properties.
fn still_result_schema(extra: Value) -> Value {
    let mut props = serde_json::Map::new();
    props.insert(
        "path".into(),
        json!({"type": "string", "description": "Absolute path of the written image file."}),
    );
    props.insert("frame".into(), json!({"type": "integer"}));
    props.insert("width".into(), json!({"type": "integer", "description": "Actual pixel width after resolution percentage."}));
    props.insert("height".into(), json!({"type": "integer", "description": "Actual pixel height after resolution percentage."}));
    props.insert("bytes".into(), json!({"type": "integer"}));
    props.insert(
        "render_ms".into(),
        json!({"type": "number", "description": "Blender frame render time, excluding Baku's PNG encoding and comparison."}),
    );
    props.insert("first_render_in_session".into(), first_render_schema());
    props.insert(
        "elapsed_ms".into(),
        json!({"type": "number", "description": "Server render time including worker startup, scene sync and preview, excluding client transport."}),
    );
    props.insert("stats".into(), stats_schema());
    props.insert("warnings".into(), render_warnings_schema());
    props.insert("degraded_warnings".into(), degraded_warnings_schema(false));
    props.insert("preview".into(), preview_result());
    if let Value::Object(extra) = extra {
        props.extend(extra);
    }
    json!({
        "type": "object",
        "properties": Value::Object(props),
        "required": ["path", "frame", "width", "height", "bytes", "render_ms", "stats"],
        "additionalProperties": false
    })
}

/// A shot (a timeline marker bound to a camera) plus which of its tile frames were reused or rendered.
fn shot_tile_schema() -> Value {
    let mut shot = shot_schema();
    shot["properties"]["reused_frames"] = json!({"type": "array", "items": {"type": "integer"}, "description": "Tile frames taken from the session cache."});
    shot["properties"]["rendered_frames"] = json!({"type": "array", "items": {"type": "integer"}, "description": "Tile frames rendered by this call."});
    shot["required"] = json!([
        "name",
        "index",
        "marker_frame",
        "frame_start",
        "frame_end",
        "frame_count",
        "camera",
        "reused_frames",
        "rendered_frames"
    ]);
    shot
}

fn shot_cache_schema() -> Value {
    json!({
        "type": "object",
        "description": "With shots: what the tile cache did.",
        "properties": {
            "enabled": {"type": "boolean", "description": "False when this call neither read nor stored tiles."},
            "reason": {"type": ["string", "null"], "description": "Why the cache was off: cache=false, a scene with point caches, simulations, bakes or sequencer strips, or a digest error."},
            "tiles_reused": {"type": "integer"},
            "tiles_rendered": {"type": "integer"},
            "digest_ms": {"type": "number", "description": "Time spent saving and digesting the scene for the cache keys."},
            "isolated_cameras": {"type": "array", "items": {"type": "string"}, "description": "Shot cameras digested on their own: editing one re-renders only its shots."},
            "entries": {"type": "integer", "description": "Tiles held by the session cache after this call."},
            "bytes": {"type": "integer", "description": "Bytes held by the session cache after this call; capped at 256 MiB."}
        },
        "required": ["tiles_reused", "tiles_rendered"],
        "additionalProperties": false
    })
}

fn render_warnings_schema() -> Value {
    json!({"type": "array", "items": {"type": "string"}, "description": "Warnings and errors Blender printed during the render (e.g. EEVEE 'Shadow buffer full', 'Too many lights'), plus notes about the request itself (e.g. an image MCP could not attach). No judgement of image content: read stats for that. GPU allocation failures (e.g. 'Could not allocate shadow atlas. Most likely out of GPU memory.') instead fail the call with BLENDER_ERROR, details.gpu_out_of_memory=true, details.gpu_messages and the would-be result in details.result."})
}

fn bloom_schema() -> Value {
    json!({
        "type": ["boolean", "object"],
        "description": "Temporarily replace the scene compositor with Render Layers → Glare. true uses BLOOM, threshold 1, size 7, strength 0.35, quality HIGH. Pass an object to override these; false or omitted keeps the scene compositor.",
        "properties": {
            "glare_type": {"type":"string", "enum":["BLOOM","FOG_GLOW"], "default":"BLOOM"},
            "quality": {"type":"string", "enum":["HIGH","MEDIUM","LOW"], "default":"HIGH"},
            "threshold": {"type":"number", "minimum":0, "maximum":1000000, "default":1},
            "strength": {"type":"number", "minimum":0, "maximum":100, "default":0.35},
            "size": {"type":"integer", "minimum":6, "maximum":9, "default":7, "description":"6–9 maps to Blender 5.3 Size 25–100% in 25% steps."}
        },
        "additionalProperties": false
    })
}

fn strict_warnings_schema() -> Value {
    json!({
        "type": "boolean", "default": false,
        "description": "Fail with BLENDER_ERROR on severe render degradation (e.g. EEVEE Shadow buffer full). Files are kept; details.degraded_warnings identifies the affected frames and details.result holds the render result. Ordinary warnings do not fail the call."
    })
}

fn degraded_warnings_schema(sequence: bool) -> Value {
    let mut properties = json!({
        "message": {"type":"string", "description":"Blender's console diagnostic."},
        "fix_hint": {"type":"string", "description":"How to fix the cause before rendering again."}
    });
    let mut required = vec!["message", "fix_hint"];
    if sequence {
        properties["frame_start"] =
            json!({"type":"integer", "description":"First frame in the affected render chunk."});
        properties["frame_end"] =
            json!({"type":"integer", "description":"Last frame in that chunk, inclusive."});
        properties["frame_step"] = json!({"type":"integer", "minimum":1});
        required.extend(["frame_start", "frame_end", "frame_step"]);
    } else {
        properties["frame"] = json!({"type":"integer", "description":"Rendered frame."});
        required.push("frame");
    }
    json!({
        "type":"array",
        "description":"Severe console warnings that can mean missing shadows, lighting or passes. Up to 20 diagnostics, deduplicated within each rendered frame or chunk. Absent when none were detected.",
        "items":{"type":"object", "properties":properties, "required":required, "additionalProperties":false}
    })
}

fn first_render_schema() -> Value {
    json!({"type": "boolean", "description": "First use of this engine in the rendering process. Render time excludes worker startup, residency wait and scene sync."})
}

/// Param choosing render.frame's settings: the scene's, or a fast preview strategy.
fn preset_schema() -> Value {
    json!({
        "title": "scene: the scene's settings; the others: small fast previews",
        "type": "string",
        "enum": ["scene", "workbench", "wireframe", "eevee_fast", "eevee_full"],
        "default": "scene",
        "description": "scene: the scene's own engine, samples, Simplify and size with any per-call overrides. Preview presets render 320x180 at 4 samples unless width/height/samples override, always PNG, and need a GPU session (without a GPU use preset scene with engine CYCLES): workbench (solid shading, no materials, lights or shadows, samples ignored), wireframe (workbench clay with every edge drawn black by Freestyle, hidden lines removed: topology and silhouette; slower than workbench), eevee_fast (simplify on, simplify_subdiv=0, materials and lighting intact, no shader recompile), eevee_full (production fidelity, simplify off)."
    })
}

/// Per-call Cycles device of render.frame, render.contact_sheet and render.sequence.
fn device_schema() -> Value {
    json!({
        "title": "Render device",
        "type": "string",
        "enum": ["AUTO", "GPU", "CPU"],
        "default": "AUTO",
        "description": "Processor this Cycles render runs on, whatever the session's device (config cycles_device, session.info gpu.cycles_device) and the scene's cycles.device are. AUTO follows the scene; fresh GPU sessions on macOS default to GPU with AUTO or METAL. CPU: render on the CPU, taking no GPU slot and not waiting for GPU admission, so it goes ahead while other sessions hold the slots. GPU: a Cycles GPU backend (OPTIX, CUDA, HIP, METAL, ONEAPI), INVALID_STATE when none is usable. AUTO reports why Cycles ran on CPU. EEVEE accepts GPU or AUTO; Workbench accepts AUTO. The override leaves the scene unchanged."
    })
}

/// render.frame's reference result. Pixels are the render's, x right, y down; a shift says
/// where the reference shows what the render shows.
fn reference_result() -> Value {
    let shift = json!({"type": "array", "items": {"type": "number"}, "minItems": 2, "maxItems": 2, "description": "[dx, dy] px: the reference shows the render's content dx right and dy down of where the render has it; move the render's content by it to match."});
    let edge = json!({"type": ["number", "null"], "description": "Edge distance in px: the mean distance from each image's edges (Sobel, thinned, Otsu threshold) to the other's nearest edge, averaged both ways; null where neither has an edge."});
    let mae = json!({"type": "number", "minimum": 0, "maximum": 255, "description": "Mean absolute RGB channel error in display bytes, before alignment."});
    let guide = json!({
        "type": "object",
        "description": "Measured cues, not causes. Corrections point from render to fitted reference. Weak or negligible corrections are omitted.",
        "properties": {
            "geometry": {"type": "string", "enum": ["aligned", "offset", "ambiguous", "flat"], "description": "Aligned or offset only for a similarity supported by textured cells across the frame. Ambiguous: insufficient texture or agreement. Flat: missing edges."},
            "inliers": {"type": "integer", "minimum": 0, "maximum": 16, "description": "Strong block matches consistent with the global transform, out of 16."},
            "target_luma": {"type": "number", "minimum": 0, "maximum": 1, "description": "Mean fitted reference luma for comparison with stats.mean_luma."},
            "edge_overlap": {"type": "number", "minimum": 0, "maximum": 1, "description": "Fraction of edges within 1 px of the other image's, averaged both ways before alignment; absent if either lacks edges."},
            "if_camera": {"type": "string", "enum": ["camera.fit({reference,render,apply:true})", "camera.fit({points,apply:true})"], "description": "If matching pose: refine from this render and reference, or start from known world/pixel points when alignment is uncertain (4+ for pose, 6+ noncoplanar for pose_lens). Verify by rendering again."},
            "reference_crop": {"type": "array", "items": {"type": "integer"}, "minItems": 4, "maxItems": 4, "description": "Only when aspects differ: reference.crop, in source pixels."},
            "to_ref": {
                "type": "object",
                "properties": {
                    "shift_px": shift,
                    "scale": {"type": "number", "description": "Multiply render content size about frame centre."},
                    "cw_deg": {"type": "number", "description": "Rotate render content clockwise by this many degrees."},
                    "ev_approx": {"type": "number", "description": "Approximate stops, positive to brighten. Median 2.2 log2(reference/render display luma), not a calibrated scene exposure."},
                    "cast_rgb8": {"type": "array", "items": {"type": "integer"}, "minItems": 3, "maxItems": 3, "description": "Signed RGB8 to add after matching brightness; median over cells."},
                    "contrast_x": {"type": "number", "description": "Multiply contrast: median ratio of brightness-normalized luma spreads. Uses 4x4 render-pixel blocks, measured on the native crop when the reference is smaller."}
                },
                "additionalProperties": false
            },
            "mae8": mae,
            "residual": {"type": "string", "enum": ["same", "small", "fine", "mixed", "coherent", "ambiguous"], "description": "Before alignment: fine differences mostly cancel in 4x4 pixel averages (possible noise or texture), coherent ones persist."},
            "check": {"type": "string", "enum": ["samples vs texture"]},
            "detail8": {"type": "array", "items": {"type": "number"}, "minItems": 2, "maxItems": 2, "description": "Fine luma detail [render, reference] at the coarser native resolution (median absolute diagonal Haar coefficient in display levels). Higher render detail can mean noise or texture even with a larger lighting error."},
            "hotspot": {
                "type": "object",
                "description": "A grid cell with concentrated coarse RGB error.",
                "properties": {
                    "crop_px": {"type": "array", "items": {"type": "integer"}, "minItems": 4, "maxItems": 4, "description": "[x, y, width, height] in render pixels from top left."},
                    "mae8": mae,
                    "to_ref_rgb8": {"type": "array", "items": {"type": "integer"}, "minItems": 3, "maxItems": 3, "description": "Local mean RGB8 of reference minus render."}
                },
                "required": ["crop_px", "mae8", "to_ref_rgb8"],
                "additionalProperties": false
            }
        },
        "required": ["geometry", "inliers", "mae8", "residual", "target_luma"],
        "additionalProperties": false
    });
    json!({
        "type": "object",
        "description": "With the reference param: the render compared with the reference, fitted to the render's size.",
        "properties": {
            "guide": guide,
            "width": {"type": "integer", "description": "The reference file's width."},
            "height": {"type": "integer"},
            "crop": {"type": "array", "items": {"type": "integer"}, "description": "[x, y, width, height] of the reference used, in reference pixels: all of it unless the aspects differ."},
            "scale": {"type": "number", "description": "Render pixels per reference pixel."},
            "aspect_differs": {"type": "boolean", "description": "The aspect ratios differ, so the reference was cropped to the render's."},
            "global": {
                "type": "object",
                "properties": {
                    "shift_px": shift,
                    "scale": {"type": "number", "description": "Size of the reference's content over the render's (above 1: the render shows it smaller), about the image centre."},
                    "rotation_deg": {"type": "number", "description": "Rotation of the reference's content against the render's, degrees, positive clockwise on screen."},
                    "edge_distance_px": edge,
                    "luma_mean": {
                        "type": "object",
                        "description": "Mean Rec. 709 luma, 0..1.",
                        "properties": {"render": {"type": "number"}, "reference": {"type": "number"}},
                        "required": ["render", "reference"],
                        "additionalProperties": false
                    },
                    "rgb_mean": {
                        "type": "object",
                        "description": "Mean [R, G, B], 0..1.",
                        "properties": {
                            "render": {"type": "array", "items": {"type": "number"}},
                            "reference": {"type": "array", "items": {"type": "number"}}
                        },
                        "required": ["render", "reference"],
                        "additionalProperties": false
                    }
                },
                "required": ["shift_px", "scale", "rotation_deg", "edge_distance_px", "luma_mean", "rgb_mean"],
                "additionalProperties": false,
                "description": "The similarity transform (shift_px of the image centre, scale, rotation_deg) fitted robustly to the 4 x 4 block matches, the edge distance and the means."
            },
            "regions": {
                "type": "object",
                "description": "The 4 x 4 grid of cells, each list row-major from the top-left (index = 4 * row + column): the cell's shift_px by block matching and edge_distance_px, both in whole px, and luma_diff (render minus reference mean luma, -1..1).",
                "properties": {
                    "shift_px": {"type": "array", "items": shift},
                    "luma_diff": {"type": "array", "items": {"type": "number"}},
                    "edge_distance_px": {"type": "array", "items": edge}
                },
                "required": ["shift_px", "luma_diff", "edge_distance_px"],
                "additionalProperties": false
            }
        },
        "required": ["width", "height", "crop", "scale", "aspect_differs", "global", "regions", "guide"],
        "additionalProperties": false
    })
}

/// The result's preview (render.frame, render.contact_sheet).
fn preview_result() -> Value {
    json!({
        "type": "object",
        "description": "The image for a model to look at, which MCP attaches: a file in the session's scratch directory named after its content (a new render has a new path, the same pixels the same one; each output path keeps only its latest preview), encoded so OpenCode passes it on unchanged: the written file's bytes when it is at most 1568 px on the long side and 5 MiB as base64 and is a JPEG, or a PNG of at most 384 KiB as base64 or 256x256 px, or a transparent PNG; else downscaled to 1568 px (never up), JPEG at the highest quality that fits 5 MiB as base64, or PNG when it is transparent (over 5% of pixels with alpha below 250); an OPEN_EXR's preview is its render colour-managed with the scene's view transform, look, exposure, gamma and display, as Blender saves a PNG.",
        "properties": {
            "path": {"type": "string"},
            "mime": {"type": "string", "enum": ["image/png", "image/jpeg"]},
            "width": {"type": "integer"},
            "height": {"type": "integer"},
            "bytes": {"type": "integer"}
        },
        "required": ["path", "mime", "width", "height", "bytes"],
        "additionalProperties": false
    })
}

fn view_schema(tile: bool) -> Value {
    let vector = json!({"type":"array","items":{"type":"number"},"minItems":3,"maxItems":3});
    let mut schema = json!({
        "type":"object","required":["location","target"],"additionalProperties":false,
        "description":"Ad hoc world-space perspective: location:[x,y,z] looks along camera -Z at target:[x,y,z]. Optional lens in mm (50), up (world +Z, +Y at the poles), clip_start and clip_end. No scene camera needed or retained. Omit camera.",
        "properties":{
            "location":vector, "target":vector, "up":vector,
            "lens":{"type":"number","minimum":1,"default":50},
            "clip_start":{"type":"number","minimum":0.000001,"default":0.1},
            "clip_end":{"type":"number","minimum":0.000001,"default":1000}
        }
    });
    if tile {
        schema["properties"]["label"] = json!({"type":"string","maxLength":200});
        schema["properties"]["frame"] =
            json!({"type":"integer","minimum":-1048574,"maximum":1048574});
    }
    schema
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            name: "render.frame".into(),
            category: "render".into(),
            summary: "Render a still or preview. Compare to a reference for alignment and lighting cues.".into(),
            description: "For a custom viewpoint without scene edits, pass view:{location:[0,-5,2],target:[0,0,0],lens:50} instead of camera.\nOverrides (width, height, percentage, samples, engine, camera, file_format, film_transparent) and the rendered frame are restored after the call; persistent scene settings are unchanged.\nIn a GPU session the call takes a machine-wide GPU slot itself; call it directly, not inside a GPU lock script.\nGPU allocation failure fails the call with BLENDER_ERROR, details.gpu_out_of_memory=true, details.gpu_messages and the would-be result in details.result.".into(),
            side_effects: "Writes one image file to disk.".into(),
            cost_hint: "Grows with resolution, samples and scene complexity; preview presets are cheap.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "frame": {"type": "integer", "description": "Frame to render. Defaults to scene.frame_current."},
                    "strict_warnings": strict_warnings_schema(),
                    "preset": preset_schema(),
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Output image file or directory. JPEG and EXR still paths cannot contain #. Defaults to an auto-named file in the session's scratch directory."
                    },
                    "width": {"type": "integer", "minimum": 4, "maximum": 65536, "description": "Width override in pixels."},
                    "height": {"type": "integer", "minimum": 4, "maximum": 65536, "description": "Height override in pixels."},
                    "percentage": {"type": "integer", "minimum": 1, "maximum": 32767, "description": "Resolution percentage override."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 16777216, "description": "Render-samples override."},
                    "engine": {"type": "string", "enum": ["BLENDER_EEVEE", "BLENDER_WORKBENCH", "CYCLES"], "description": "Engine override; preset scene only."},
                    "view": view_schema(false),
                    "camera": {"type": "string", "minLength": 1, "description": "Camera object to render through; scene.camera and camera-bound markers are restored afterwards."},
                    "file_format": {"type": "string", "enum": ["PNG", "JPEG", "OPEN_EXR"], "description": "Output format override (default: the scene's, which must be one of these); preset scene only, as the preview presets always write PNG."},
                    "bloom": bloom_schema(),
                    "film_transparent": {"type": "boolean", "description": "Transparent-film override."},
                    "device": device_schema(),
                    "farm": {
                        "type": "string",
                        "enum": ["local", "remote", "split", "auto"],
                        "default": "local",
                        "description": "remote: offer this still to a paired farm worker first; this machine renders it if no worker takes it in time or the worker fails. split: this machine renders floor(samples/3) samples (at least 1) and a worker the rest; device MIXED, else it falls back to this machine. auto: choose local, remote or split from this session's measured timings for the scene, camera and Cycles backend (local and worker render time against pixels x samples, remote setup and transfer); it renders here until a local render was measured, assumes an unmeasured worker is no faster plus ~20 s setup, leaves only when predicted >=15% and >=2 s faster, and backs off after a fallback. History is in memory only, per daemon. Only preset scene Cycles stills of the saved scene with 8-bit RGB/RGBA PNG output and a scene camera; any engine, camera, view, film_transparent, bloom, device or simplify_subdiv override renders locally with farm_ineligibility (auto: farm.reason). width, height, percentage, samples, frame, path, attach and reference work. No shared-frame pixel comparison is made: remote and split accept any worker the farm's trust, release and mixed-profile policy admits, and warn when its profile differs. Result farm says who rendered it and, for auto, why."
                    },
                    "attach": {
                        "type": "string",
                        "enum": ["full", "small", "none"],
                        "title": "Full comparison, current view ≤512px, or numbers only",
                        "description": "Default full: attach the model preview (comparison if reference is set). Small shows just the new view, at most 512 px on its long edge. None omits preview, useful for intermediate trials. All modes write and measure the same full-resolution image."
                    },
                    "reference": {
                        "title": "Target image. reference.guide gives camera.fit, colour, lighting and local error cues; global and regions measure alignment",
                        "type": "string",
                        "minLength": 1,
                        "description": "PNG or JPEG path, distinct from the output file. Largest centred crop with the render's aspect ratio, scaled to the render's size (reference.crop, reference.scale, reference.aspect_differs). With attach=full the difference panel is render minus reference luma: red brighter, blue darker, black equal; the reference's edges white, the render's green."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: still_result_schema(
                json!({
                    "preset": {"type": "string", "enum": ["scene", "workbench", "wireframe", "eevee_fast", "eevee_full"]},
                    "engine": {"type": "string"},
                    "device": {"type": "string", "description": "Processor the frame rendered on: CPU, or the Cycles GPU backend (OPTIX, CUDA, HIP, METAL, ONEAPI); MIXED for a split still, GPU for the GPU engines."},
                    "samples": {"type": "integer", "description": "Samples rendered with (override, preset's, else the scene's); absent for Workbench in preset scene."},
                    "simplify_subdiv": {"type": ["integer", "null"], "description": "Preview presets: Simplify subdivision level forced for this call; null when the preset turned Simplify off."},
                    "file_format": {"type": "string", "description": "Format written: the file_format param, else the scene's."},
                    "camera": {"type": ["string", "null"], "description": "Camera object name, or null for an ad hoc view or no camera."},
                    "auto_camera":{"type":"string","description":"Scene camera selected by name for this render only."},
                    "fallback_engine":{"type":"string","enum":["CYCLES"],"description":"Implicit EEVEE rendered on CPU for this frame only."},
                    "camera_source": {"type": ["string", "null"], "enum": ["override", "marker", "scene", "view", null], "description": "Where camera came from: an ad hoc view, the camera param, the camera-bound timeline marker active at the frame, or scene.camera."},
                    "canvas": {"type":"array","items":{"type":"integer","minimum":1},"minItems":2,"maxItems":2,"description":"OPEN_EXR: full render gate [width,height] before cropping."},
                    "border": {"type":"array","items":{"type":"number","minimum":0,"maximum":1},"minItems":4,"maxItems":4,"description":"OPEN_EXR: normalized Blender [xmin,ymin,xmax,ymax], bottom-left origin."},
                    "render_window": {"type":"array","items":{"type":"integer","minimum":0},"minItems":4,"maxItems":4,"description":"OPEN_EXR: gate placement [x,y,width,height], top-left origin."},
                    "dataWindow": {"type":"array","items":{"type":"integer"},"minItems":4,"maxItems":4,"description":"OPEN_EXR: inclusive pixel data bounds [xmin,ymin,xmax,ymax] in file coordinates."},
                    "displayWindow": {"type":"array","items":{"type":"integer"},"minItems":4,"maxItems":4,"description":"OPEN_EXR: inclusive display bounds [xmin,ymin,xmax,ymax] in file coordinates."},
                    "sha256": {"type":"string","pattern":"^[0-9a-f]{64}$","description":"OPEN_EXR: SHA-256 digest of the file bytes."},
                    "reference": reference_result(),
                    "farm": {
                        "type": "object",
                        "description": "farm remote, split or auto only: where the still rendered.",
                        "properties": {
                            "requested": {"type": "string", "enum": ["remote", "split", "auto"]},
                            "rendered_on": {"type": "string", "enum": ["worker", "home", "split"], "description": "worker, this machine (home), or both (split)."},
                            "worker": {"type": "string", "description": "The worker's public endpoint id."},
                            "device": {"type": "string", "description": "Cycles backend that rendered the still; MIXED for split."},
                            "devices": {"type": "object", "description": "split only: home and worker Cycles backends.", "properties": {"home": {"type": "string"}, "worker": {"type": "string"}}, "required": ["home", "worker"], "additionalProperties": false},
                            "samples": {"type": "object", "description": "split only, when the sample count is known: samples each side rendered.", "properties": {"home": {"type": "integer", "minimum": 1}, "worker": {"type": "integer", "minimum": 1}}, "required": ["home", "worker"], "additionalProperties": false},
                            "profile": {"type": "string", "enum": ["exact", "mixed"], "description": "Whether the worker's certified render profile equals this machine's."},
                            "pixel_comparison": {"type": "boolean", "description": "Always false: no shared frame was compared."},
                            "split": {"type":"object","description":"Actual [start,end) sample ranges and finishing settings.","properties":{
                                "total_samples":{"type":"integer"},
                                "home_samples":{"type":"array","items":{"type":"integer"},"minItems":2,"maxItems":2},
                                "worker_samples":{"type":"array","items":{"type":"integer"},"minItems":2,"maxItems":2},
                                "worker_range_rendered_on":{"enum":["worker","home"]},
                                "combined":{"enum":["scene_linear_sample_weighted"]},
                                "denoised":{"type":"boolean"},"adaptive":{"type":"boolean"}
                            },"additionalProperties":false},
                            "dispatched": {"type": "boolean", "description": "Home only: the farm ran the still and home rendered it after the worker could not."},
                            "placement": {"type": "string", "enum": ["local", "remote", "split"], "description": "auto only: the placement chosen; rendered_on says where it actually rendered."},
                            "reason": {"type": "string", "description": "auto only: predicted_faster, predicted_local, cold_local_first, refresh_local, recent_fallback, farm_disabled, farm_unavailable, a scene restriction, or a farm availability reason such as session_not_granted, worker_busy, worker_offline, no_sandbox, stale_broker, broker_offline or broker_unavailable."},
                            "estimate_ms": {"type": "object", "description": "auto only, when history was consulted: predicted wall ms per placement; split null when samples < 2.", "properties": {"local": {"type": "integer"}, "remote": {"type": "integer"}, "split": {"type": ["integer", "null"]}}, "additionalProperties": false},
                            "history": {"type": "object", "description": "auto only: measured stills behind the local, worker and split estimates.", "properties": {"local": {"type": "integer"}, "remote": {"type": "integer"}, "split": {"type": "integer"}}, "additionalProperties": false}
                        },
                        "required": ["requested", "rendered_on", "device"],
                        "additionalProperties": false
                    },
                }),
            ),
            examples: vec![
                CommandExample {
                    params: json!({"view":{"location":[0,-5,2],"target":[0,0,0],"lens":50},"preset":"workbench"}),
                    note: "Custom viewpoint without scene edits.".into()
                },
                CommandExample {
                    params: json!({"preset": "workbench", "frame": 1}),
                    note: "Small workbench check of framing and layout at frame 1".into()
                },
                CommandExample {
                    params: json!({"preset": "eevee_fast", "width": 160, "height": 90}),
                    note: "Tiny EEVEE look check of the current frame".into()
                },
                CommandExample {
                    params: json!({"frame": 1}),
                    note: "Render frame 1 with the scene's configured resolution and samples".into()
                },
                CommandExample {
                    params: json!({
                        "frame": 24,
                        "path": "/tmp/shots/hero_0024.png",
                        "width": 1920,
                        "height": 1080,
                        "samples": 64
                    }),
                    note: "Full-resolution still with a temporary quality override".into()
                }
            ],
            mutating: false,
            scene_write: crate::schema::SceneWrite::Never,
            returns_image: true,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "render.contact_sheet".into(),
            category: "render".into(),
            summary: "Labelled grid of shots, cameras, frames or images. → render.sequence: every frame.".into(),
            description: "For multi-angle inspection use views:[{label:\"Hero\",location:[0,-5,2],target:[0,0,0],lens:50}, ...] instead of adding scene cameras.\nSource order without shots/frames/count/labels_from_markers: shots when timeline markers have cameras bound; else, when the scene has several cameras, one tile per camera at the current frame, labelled with the camera; else 8 frames sampled across the frame range when an action exists; else the current frame.\nVariant grids: one variant per frame, camera switched by camera-bound timeline markers, properties keyed CONSTANT.\nTiles are rendered with as few render calls as possible; tiling and labels are composed in Rust.\nUnset tile_width and tile_height make the sheet 1024 pixels wide with tiles of the scene's aspect, and the tiles shrink so the composed sheet fits 1536x1300 however many rows the grid has (past that an image is downscaled before it is read, so the pixels cost tokens and show nothing); a tile_width or tile_height you pass is used exactly.\nUse render.frame for a single still.\nSprite sheet: {frames, cols, gutter: 0, label_position: \"none\", alpha: true} with film_transparent; cells gives each frame's rectangle.".into(),
            side_effects: "Writes the sheet PNG, its cells.json sidecar and temporary per-tile files; overrides resolution (and samples, engine, simplify in the preview presets) and the current frame during the call, then restores them.".into(),
            cost_hint: "One render per tile; grows with tile count, tile size and preset.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "detail": crate::detail_param("render timings, the tile layout, sheet statistics, the shot report and the rest of the cache report; the path, preview, the cells.json sidecar, source, size, grid, frames, cache counts and warnings stay."),
                    "targets":{"type":"array","minItems":1,"maxItems":512,"items":{"type":"string","minLength":1},"description":"One temporary perspective per named scene object, framed on its evaluated world bounds at the current frame. Alternative to views, images, shots or frame selection."},
                    "stats_overlay":{"type":"boolean","default":false,"description":"With targets, label each tile with mesh triangle count and XYZ world bounds size."},
                    "views": {
                        "type":"array","minItems":1,"maxItems":512,"items":view_schema(true),
                        "description":"Inspect custom 3D viewpoints in order without editing the scene or creating cameras yourself. Each entry: {location:[x,y,z],target:[x,y,z],lens?,up?,clip_start?,clip_end?,label?,frame?}. Defaults: current frame, 50 mm, label above each tile. Replaces shots, frames, labels and images."
                    },
                    "images": {
                        "title": "Existing PNG/JPEG files to tile instead of rendering",
                        "anyOf": [
                            {"type": "string", "minLength": 1},
                            {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 512,
                                "items": {"anyOf": [
                                    {"type": "string", "minLength": 1},
                                    {"type": "object", "properties": {"path": {"type": "string", "minLength": 1}, "frame": {"type": "integer"}}, "required": ["path"], "additionalProperties": {}}
                                ]}
                            }
                        ],
                        "description": "Tile existing PNG/JPEG files instead of rendering (no GPU): a directory or pattern (dir/frame_*.png) ordered by the frame number in each file name, or a list of paths or {path, frame} rows (render.sequence frames rows as-is) kept in order, where a file whose name has no frame number (target.png) is a plain image: no frame, labelled with its file name. frames, frame_start, frame_end, shots and labels_from_markers pick or label images by frame, so every image they see needs one. Not combinable with preset, samples, warmup or cache."
                    },
                    "frames": {
                        "type": "array",
                        "items": {"type": "integer"},
                        "minItems": 1,
                        "maxItems": 256,
                        "description": "Explicit frame numbers to render, in grid order; takes precedence over count."
                    },
                    "count": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 256,
                        "description": "Number of frames sampled evenly across frame_start..frame_end."
                    },
                    "frame_start": {"type": "integer", "description": "Start of the sampling range, or of the range shots are resolved over. Defaults to scene.frame_start."},
                    "frame_end": {"type": "integer", "description": "End of the sampling range, or of the range shots are resolved over. Defaults to scene.frame_end."},
                    "shots": {"type": "boolean", "default": false, "description": "One tile per timeline-marker shot (or per_shot tiles), labelled \"shot / camera\", reusing cached tiles whose inputs did not change. Not combinable with frames, count or labels_from_markers."},
                    "per_shot": {"type": "integer", "minimum": 1, "maximum": 64, "default": 1, "description": "With shots: frames per shot, taken at the centres of equal parts of the shot (1 = the middle frame); one row per shot when above 1."},
                    "cache": {"type": "boolean", "default": true, "description": "Shot sheets only (shots, or markers bound to cameras): reuse and store tiles in the session tile cache; false renders every tile and stores none. Frame sheets always render every tile."},
                    "cols": {"type": "integer", "minimum": 1, "maximum": 32, "description": "Grid columns. Defaults to ceil(sqrt(frame_count)), or to per_shot with shots and per_shot > 1."},
                    "tile_width": {"type": "integer", "minimum": 16, "maximum": 2048, "description": "Per-frame tile width in pixels. Defaults to what fills a 1024-pixel-wide sheet, or to 320 with images."},
                    "tile_height": {"type": "integer", "minimum": 16, "maximum": 2048, "description": "Per-frame tile height in pixels. Defaults to the tile width at the scene's aspect, or to 180 with images, where a missing side follows the first image's aspect."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 256, "description": "Render samples per tile; ignored by workbench. Defaults to the scene's own samples with preset scene, 4 in the preview presets."},
                    "preset": {
                        "type": "string",
                        "enum": ["scene", "workbench", "wireframe", "eevee_fast", "eevee_full"],
                        "default": "scene",
                        "description": "How tiles render: scene = the scene's engine, samples, Simplify, colour management and compositor, matching render.frame of that frame at the tile size; workbench, wireframe, eevee_fast and eevee_full are render.frame's preview presets. Defaults to eevee_fast when shots is true."
                    },
                    "gutter": {"type": "integer", "minimum": 0, "maximum": 32, "default": 2, "description": "Gutter between the tiles, in pixels (nothing to do with a render border, which ba never sets)."},
                    "label_scale": {"type": "integer", "minimum": 0, "maximum": 16, "description": "Pixel-font scale; 0 auto-sizes from the tile dimensions. Custom labels shrink to half, then clip with '..' to fit the tile width."},
                    "labels": {
                        "type": "array",
                        "items": {"type": "string", "maxLength": 200},
                        "minItems": 1,
                        "maxItems": 512,
                        "description": "One label per rendered frame, in the order of frames (or of the frames sampled by count), drawn instead of the frame number; an empty string keeps the number. Length mismatch raises VALIDATION_ERROR. The pixel font covers A-Z, a-z, 0-9 and common punctuation."
                    },
                    "label_position": {"type": "string", "enum": ["over", "above", "none"], "default": "above", "description": "Label placement: over = dark strip over the top of each tile; above = band above each tile, leaving the render visible; none = not drawn, 'labels' still reported."},
                    "labels_from_markers": {"type": "boolean", "default": false, "description": "Label each tile with the name of the timeline marker at or before its frame, falling back to the frame number before the first marker and for unnamed markers; ignored when labels is given. Not combinable with shots."},
                    "title": {"type": "string", "maxLength": 200, "description": "Title drawn centred in a dark header strip across the top of the sheet; adds 11 x label_scale pixels of height."},
                    "warmup": {"type": "boolean", "default": false, "description": "Render the first frame once as a throwaway before the tiles, reporting its cost in warmup_render_ms instead of in frame_times_ms / frame_ms."},
                    "alpha": {"type": "boolean", "default": false, "description": "RGBA sheet: tiles keep their alpha (renders with film_transparent, PNG images), gutters and empty cells are transparent, label and title plates stay opaque."},
                    "device": device_schema(),
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Output PNG path. Defaults to a temp path in the session scratch dir."
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "width": {"type": "integer"},
                    "height": {"type": "integer"},
                    "cols": {"type": "integer"},
                    "rows": {"type": "integer"},
                    "frames": {"type": "array", "items": {"type": ["integer", "null"]}, "description": "Frame of each tile; null for a plain image."},
                    "images": {"type": "array", "items": {"type": "string"}, "description": "With images: the file of each tile, in grid order."},
                    "labels": {"type": "array", "items": {"type": "string"}, "description": "Label drawn on each tile, in grid order: custom text or the F001-style frame label."},
                    "title": {"type": ["string", "null"]},
                    "label_position": {"type": "string", "enum": ["over", "above", "none"], "description": "Resolved label placement."},
                    "preset": {"type": "string", "enum": ["scene", "workbench", "wireframe", "eevee_fast", "eevee_full"]},
                    "engine": {"type": "string", "description": "Render engine the tiles used."},
                    "source": {"type": "string", "enum": ["shots", "cameras", "frames", "still", "views"], "description": "What the tiles show; absent with images."},
                    "tile_width": {"type": "integer", "description": "Resolved tile width in pixels."},
                    "tile_height": {"type": "integer", "description": "Resolved tile height in pixels."},
                    "label_scale": {"type": "integer", "description": "Pixel-font scale used, auto-sized when label_scale was 0."},
                    "render_mode": {"type": "string", "enum": ["anim", "anim_per_frame"], "description": "Shape of the frame list: anim when it fits one stepped range (gcd of the gaps, at most 4x the requested frames), anim_per_frame otherwise; either way one call renders exactly the requested frames."},
                    "anim_frames_rendered": {"type": "integer", "description": "Frames Blender reported rendering for the tiles, excluding the warm-up frame; with shots only the tiles not taken from the cache."},
                    "planned_frames": {"type": "integer", "description": "Frames in the stepped range (anim) or in the requested list (anim_per_frame)."},
                    "requested_frames": {"type": "number"},
                    "compose_ms": {"type": "number", "description": "Time spent tiling, labelling and encoding the sheet."},
                    "stats": stats_schema(),
                    "frame_ms": {"type": "number", "description": "Average per-frame render time."},
                    "frame_times_ms": {"type": "array", "items": {"type": "number"}, "description": "Per-frame wall times in grid order, from each tile's file write; falls back to the average when Blender reports a different frame count. With shots: only the tiles rendered by this call."},
                    "first_frame_ms": {"type": ["number", "null"], "description": "Wall time of the first tile, from the render call start to its file write, including depsgraph sync and any shader compilation."},
                    "steady_frame_ms": {"type": ["number", "null"], "description": "Mean wall time of the tiles after the first; null with a single tile."},
                    "warmup_ms": {"type": ["number", "null"], "description": "first_frame_ms - steady_frame_ms, never below zero: the one-off warm-up the first tile paid, mostly shader compilation; an estimate."},
                    "warmup_render_ms": {"type": ["number", "null"], "description": "Wall time of the throwaway warm-up frame; null unless warmup was set."},
                    "first_render_in_session": {"type": "boolean", "description": "First use of this engine in the rendering process with warmup off."},
                    "elapsed_ms": {"type": "number", "description": "Server render time including worker startup and scene sync, excluding client transport."},
                    "bytes": {"type": "integer"},
                    "preview": preview_result(),
                    "shots": {
                        "type": "array",
                        "description": "With shots: each timeline-marker shot, plus the tile frames reused and rendered.",
                        "items": shot_tile_schema()
                    },
                    "cache": shot_cache_schema(),
                    "warnings": render_warnings_schema(),
                    "cells": {"type": "string", "description": "Path of the cells.json sidecar next to the sheet: per cell its index, row, col, pixel rect [x, y, w, h], frame (null for a plain image), time in seconds from the scene start (with a frame), label, shot and camera when it has them, mean_luma (0..1), clipped (share of pixels with luma >= 250/255), near_black (share <= 5/255) and blank."},
                    "more": crate::more_schema()
                },
                "required": ["path", "cells", "width", "height", "cols", "rows", "frames", "elapsed_ms", "preview"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"views":[{"label":"Hero","location":[0,-5,2],"target":[0,0,0],"lens":50},{"label":"Top","location":[0,0,6],"target":[0,0,0]}],"preset":"workbench"}),
                    note: "Custom 3D angles without adding scene cameras.".into()
                },
                CommandExample {
                    params: json!({"path": "/tmp/sheet.png", "frames": [1, 24]}),
                    note: "Two frames tiled into one review sheet".into()
                },
                CommandExample {
                    params: json!({
                        "frames": [1, 12, 24, 36],
                        "tile_width": 320,
                        "tile_height": 180,
                        "samples": 4,
                        "preset": "workbench"
                    }),
                    note: "Fast 2x2 Workbench review sheet of four key frames".into()
                },
                CommandExample {
                    params: json!({"count": 9, "frame_start": 1, "frame_end": 48, "cols": 3}),
                    note: "Nine frames sampled evenly across the scene range, rendered with the scene's own engine and settings".into()
                },
                CommandExample {
                    params: json!({"shots": true, "tile_width": 320, "tile_height": 180}),
                    note: "One eevee_fast tile per camera-marker shot; repeat calls re-render only the shots that changed".into()
                },
                CommandExample {
                    params: json!({
                        "frames": [1, 2, 3, 4],
                        "labels": ["18mm wide", "35mm f/2.8", "50mm h=0.9m", "85mm portrait"],
                        "title": "Lens sweep",
                        "tile_width": 480,
                        "tile_height": 270,
                        "preset": "eevee_fast"
                    }),
                    note: "Labelled variant grid: one variant per frame (cameras switched by timeline markers) with a title header".into()
                },
                CommandExample {
                    params: json!({"frames": [1, 2, 3, 4], "labels_from_markers": true, "cols": 4}),
                    note: "Name each tile after the timeline marker at or before its frame".into()
                },
                CommandExample {
                    params: json!({"images": "/tmp/renders/frame_*.png", "count": 12, "labels_from_markers": true}),
                    note: "Twelve frames sampled from a rendered sequence on disk, without rendering".into()
                }
            ],
            mutating: false,
            scene_write: crate::schema::SceneWrite::Never,
            returns_image: true,
            plane: CommandPlane::Scene,
        },
        CommandSpec {
            name: "render.sequence".into(),
            category: "render".into(),
            summary: "Numbered PNGs in out_dir, optional MP4. → render.contact_sheet: review; render.frame: still.".into(),
            description: "Chunks are contiguous; one ba_render_anim call per chunk reuses the render depsgraph and compiled shaders. Every expected frame file is verified to exist.\nRenders in this session, one contiguous slice at a time; output is identical whatever the chunk size, and job.cancel cancels the remaining frames.\nOccupies this session even as a background job; use another session for other scene work meanwhile and job.wait for the result.\nAfter success use render.contact_sheet --images for grids and ba edit conform for ordered PNGs, holds and WAV trim/fade/mux; then ba edit verify and sheet. For eligible verified reuse set the same absolute BAKU_FRAME_STORE before daemon and editor startup (guide: edit).\nQueues for its own GPU slot (gpu_wait_ms); do not wrap it in a GPU lock script.\nThe compact result leaves the per-frame rows and per-chunk timings out, since they grow with the range, and keeps the frames ba found blank.".into(),
            side_effects: "Writes one PNG per rendered frame into out_dir (overwriting existing frame_####.png) plus the optional MP4, and temporarily overrides resolution/samples/engine before restoring them.".into(),
            cost_hint: "One full render per frame; grows with frames and samples. Use background:true with job.wait.".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "frame_start": {"type": "integer", "description": "First frame. Defaults to scene.frame_start."},
                    "frame_end": {"type": "integer", "description": "Last frame. Defaults to scene.frame_end."},
                    "frame_step": {"type": "integer", "minimum": 1, "maximum": 1048574, "default": 1, "description": "Stride between rendered frames."},
                    "out_dir": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Directory that receives the frame_####.png files; created when missing."
                    },
                    "chunk_size": {"type": "integer", "minimum": 1, "maximum": 10000, "default": 10, "description": "Frames per chunk."},
                    "width": {"type": "integer", "minimum": 4, "maximum": 65536, "description": "Render width override in pixels."},
                    "height": {"type": "integer", "minimum": 4, "maximum": 65536, "description": "Render height override in pixels."},
                    "percentage": {"type": "integer", "minimum": 1, "maximum": 32767, "description": "Resolution percentage override."},
                    "samples": {"type": "integer", "minimum": 1, "maximum": 16777216, "description": "Render-samples override."},
                    "fps": {"type": "integer", "minimum": 1, "maximum": 32767, "description": "Frame rate used when encoding the MP4. Defaults to the scene's frame rate (fps / fps_base)."},
                    "audio": {"type": "string", "minLength": 1, "description": "Audio file (WAV, FLAC, MP3, AAC, ...) muxed into the video as AAC, padded with silence or cut at the last frame: exactly as long as the video, to the sample, both from time 0; no limiter or loudness normalisation. Needs encode_mp4."},
                    "device": device_schema(),
                    "bloom": bloom_schema(),
                    "farm_calibration": {"type":"string","enum":["default","strict","off"],"default":"default","description":"--farm-calibration default: mean error <= 2 and p99.99 <= 32 per 8-bit channel. strict uses max <= 32 instead. off skips the shared-frame check for trusted fleets. With farm remote only off (or omitted) is accepted."},
                    "farm": {"type":"string","enum":["shared","remote"],"default":"shared","description":"shared: the ordinary schedule (home renders the first frame and shares the rest with paired workers when the farm is on). remote: seal the scene once and render every frame, including a single frame, on one paired worker the broker chooses at start, in leases of up to min(chunk_size, 64) frames on one prepared offer; this machine renders nothing, even to recover, and no frame is compared (no calibration). The worker must be granted this session and admitted by the farm's release and mixed-profile policy; a busy worker gets the staging wait (>= 120 s) to take its first lease and again after a yield. Unavailability, a refused or failed frame, a lost connection, revocation, an outdated broker, cancellation or an unsupported scene (not Cycles, non 8-bit RGB/RGBA PNG, border, multiview, unsealable inputs) fail the call with details.reason and publish nothing. Frame reuse is off. Result device and farm name the worker's backend; a differing profile adds a warning."},
                    "strict_warnings": strict_warnings_schema(),
                    "encode_mp4": {
                        "title": "MP4 file path (not a bool)",
                        "type": "string",
                        "minLength": 1,
                        "description": "MP4 output path (H.264 at CRF 20, yuv420p, written by the library's FFmpeg as stock Blender writes FFMPEG output; an odd width or height loses its last column or top row); relative paths resolve inside out_dir."
                    },
                    "detail": crate::detail_param("the per-frame rows (frame, path, luminance) and the per-chunk timings (more names the call that returns them); the output directory, the frame and chunk counts, the timings, the engine, samples, resolution and device, the video path, the frames ba found blank and warnings stay."),
                },
                "required": ["out_dir"],
                "additionalProperties": false
            }),
            result_schema: json!({
                "type": "object",
                "properties": {
                    "out_dir": {"type": "string"},
                    "frames_rendered": {"type": "integer"},
                    "frame_count": {"type": "integer", "minimum": 1, "description": "Frames the range selects."},
                    "chunk_size": {"type": "integer", "minimum": 1, "description": "Frames per ba_render_anim call."},
                    "frames": {
                        "type": "array",
                        "description": "Every written frame in frame order, each with its file and image stats (as render.frame); stats absent when the file could not be read.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "frame": {"type": "integer"},
                                "path": {"type": "string"},
                                "mean_luma": {"type": "number"},
                                "clipped_pct": {"type": "number"},
                                "is_blank": {"type": "boolean"}
                            },
                            "required": ["frame", "path"],
                            "additionalProperties": false
                        }
                    },
                    "chunks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "frame_start": {"type": "integer"},
                                "frame_end": {"type": "integer"},
                                "elapsed_ms": {"type": "number"},
                                "frame_count": {"type": "integer"},
                                "first_frame_ms": {"type": ["number", "null"], "description": "First frame of the chunk, including its render setup and shader compilation."}
                            },
                            "required": ["frame_start", "frame_end", "elapsed_ms"],
                            "additionalProperties": false
                        }
                    },
                    "first_frame_ms": {"type": ["number", "null"], "description": "First frame, from render call start to its file write; includes depsgraph sync and shader compilation."},
                    "steady_frame_ms": {"type": ["number", "null"], "description": "Mean wall time of the frames that were not first in their chunk; null when every chunk has one frame."},
                    "warmup_ms": {"type": ["number", "null"], "description": "first_frame_ms - steady_frame_ms (>= 0): estimated one-off warm-up the first frame paid, mostly shader compilation on a cold daemon."},
                    "first_render_in_session": {"type": "boolean", "description": "First use of this engine in the rendering process."},
                    "elapsed_ms": {"type": "number", "description": "Server render time including worker startup and scene sync, excluding client transport."},
                    "video_path": {"type": ["string", "null"]},
                    "engine": {"type": "string"},
                    "samples": {"type": ["integer", "null"], "description": "Samples per frame (override, else the scene's); null for Workbench."},
                    "resolution": {"type": "array", "items": {"type": "integer"}, "minItems": 3, "maxItems": 3, "description": "[width, height, percentage] the frames rendered at (overrides, else the scene's)."},
                    "device": {"type": "string", "description": "Cycles compute backend (CPU, CUDA, OPTIX, ...), or GPU for EEVEE and Workbench; MIXED when a shared farm run calibrated another backend; with farm remote, the worker's backend."},
                    "farm": {
                        "type": "object",
                        "description": "farm remote only: the worker that rendered every frame.",
                        "properties": {
                            "requested": {"type": "string", "enum": ["remote"]},
                            "rendered_on": {"type": "string", "enum": ["worker"]},
                            "worker": {"type": "string", "description": "The worker's public endpoint id."},
                            "device": {"type": "string", "description": "Cycles backend the worker rendered with."},
                            "profile": {"type": "string", "enum": ["exact", "mixed"], "description": "Whether the worker's certified render profile equals this machine's; mixed adds a warning."},
                            "pixel_comparison": {"type": "boolean", "description": "Always false: no frame was compared with this machine."},
                            "frames": {"type": "integer", "minimum": 1, "description": "Frames the worker rendered and home verified."},
                            "home_frames": {"type": "integer", "enum": [0], "description": "Frames rendered here: always 0."}
                        },
                        "required": ["requested", "rendered_on", "worker", "device", "profile", "pixel_comparison", "frames", "home_frames"],
                        "additionalProperties": false
                    },
                    "warnings": render_warnings_schema(),
                    "degraded_warnings": degraded_warnings_schema(true),
                    "blank_frames": {"type": "array", "items": {"type": "integer"}, "description": "Frames whose image has no variance (nothing rendered, or a flat frame): the ones worth looking at. Absent when none are."},
                    "more": {"type": "object", "description": "What the compact result left out and the call that returns it."}
                },
                "required": ["out_dir", "frames_rendered", "elapsed_ms", "engine", "samples", "resolution", "device"],
                "additionalProperties": false
            }),
            examples: vec![
                CommandExample {
                    params: json!({"frame_start": 1, "frame_end": 48, "out_dir": "/tmp/shot", "chunk_size": 8}),
                    note: "Warm-daemon chunked sequence render".into()
                },
                CommandExample {
                    params: json!({
                        "frame_start": 1,
                        "frame_end": 96,
                        "out_dir": "/tmp/shot",
                        "chunk_size": 12,
                        "encode_mp4": "/tmp/shot/sequence.mp4"
                    }),
                    note: "Chunked sequence plus MP4 encode".into()
                }
            ],
            mutating: false,
            scene_write: crate::schema::SceneWrite::Never,
            returns_image: false,
            plane: CommandPlane::Scene,
        },
    ]
}
