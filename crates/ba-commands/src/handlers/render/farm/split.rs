//! render.frame's split-sample Cycles still: one still rendered concurrently by this machine and
//! a paired worker, each over a disjoint range of the same sample sequence.
//!
//! Both lanes render a range through the same primitive, [`render_split_unit`]: Cycles' own
//! sample subset (`use_sample_subset`, `sample_offset`, `sample_subset_length`) of a render whose
//! sample count is the still's total, so the two ranges are exactly the samples one local render
//! would take. A range is never denoised, composited or colour-managed. Its scene-linear passes
//! (Combined RGBA, the denoiser's normal and albedo guides and Cycles' per-pixel sample count)
//! travel as a bounded RGBA8 *carrier* PNG, one pixel per little-endian f32 ([`SPLIT_PLANES`]
//! planes stacked top to bottom), which the farm already validates and canonicalises losslessly.
//!
//! The home decodes each carrier in safe Rust against the dimensions it asked for, merges them
//! with Cycles' merge weighting (`ImageMerger`'s per-pixel sample-count average), writes the
//! merged passes to its own private EXR and runs Cycles' offline denoiser on it once with the
//! scene's settings, then colour-manages the result once with the scene's view settings through
//! Blender's own image save. No remote file is ever handed to Blender or OpenImageIO, and display
//! pixels are never averaged.
//!
//! What this cannot reproduce stays local, said so: the compositor, the sequencer, Freestyle and
//! more than one view layer.

use super::super::super::jobs;
use super::super::{
    TempDir, cancelled_render, check_freestyle_script_error, cpath, ensure_render_device,
    find_anim_file, invalid, io_err, last_shim_error, render_err, rna_bool, rna_str, unique_path,
};
use super::{FRAME_STEM, MAX_RETURNED_BYTES, Report, Still, on_farm_frame};
use crate::render_plan;
use ba_protocol::farm::{
    Calibration, Device, Outcome, Placement, Product, Recipe, RenderLane, RunSpec, SPLIT_PLANES,
    Unit,
};
use ba_protocol::{CommandError, ErrorCode};
use blender_sys::BlenderEngine;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Instant;

const PLANES: usize = SPLIT_PLANES as usize;
/// Index of the per-pixel sample fraction plane.
const SAMPLE_PLANE: usize = PLANES - 1;
/// The render layer name of the EXRs this module writes for Cycles' offline denoiser.
const LAYER: &str = "BaSplit";
/// Each carrier plane: the pass and channel of a Blender multilayer EXR.
const PASSES: [(&str, &str); PLANES] = [
    ("Combined", "R"),
    ("Combined", "G"),
    ("Combined", "B"),
    ("Combined", "A"),
    ("Denoising Normal", "X"),
    ("Denoising Normal", "Y"),
    ("Denoising Normal", "Z"),
    ("Denoising Albedo", "R"),
    ("Denoising Albedo", "G"),
    ("Denoising Albedo", "B"),
    ("Debug Sample Count", "X"),
];
/// Cycles writes the sample fraction in floats; allow rounding above one.
const FRACTION_SLACK: f32 = 1e-3;

/// One sample range's scene-linear passes: [`PLANES`] planes of `width * height` floats each,
/// rows top to bottom, in [`PASSES`] order.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Passes {
    pub width: u32,
    pub height: u32,
    /// Samples in the range (the sample fraction plane is relative to it).
    pub samples: u32,
    pub planes: Vec<f32>,
}

impl Passes {
    fn pixels(&self) -> usize {
        self.width as usize * self.height as usize
    }

    fn plane(&self, index: usize) -> &[f32] {
        let n = self.pixels();
        &self.planes[index * n..(index + 1) * n]
    }

    /// The same passes with the rows in the other order.
    fn flipped(&self) -> Self {
        let (w, n) = (self.width as usize, self.pixels());
        let mut planes = Vec::with_capacity(self.planes.len());
        for plane in self.planes.chunks_exact(n) {
            for row in plane.chunks_exact(w).rev() {
                planes.extend_from_slice(row);
            }
        }
        Self {
            planes,
            ..self.clone()
        }
    }
}

fn internal(message: impl Into<String>) -> CommandError {
    CommandError::new(ErrorCode::InternalError, message)
        .with_hint("The split still published nothing; retry the render.")
}

// --------------------------------------------------------------------------- //
// The carrier
// --------------------------------------------------------------------------- //

/// The range's passes as its carrier PNG: one RGBA8 pixel per little-endian f32, planes stacked.
pub(crate) fn encode_carrier(passes: &Passes) -> Result<Vec<u8>, String> {
    let n = passes.pixels();
    if passes.planes.len() != n * PLANES {
        return Err(format!(
            "a split range has {} floats, expected {}",
            passes.planes.len(),
            n * PLANES
        ));
    }
    let rows = passes
        .height
        .checked_mul(SPLIT_PLANES)
        .ok_or("the carrier is too tall")?;
    let bytes: Vec<u8> = passes
        .planes
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, passes.width, rows);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    // Sub with four bytes per pixel subtracts the same byte of the previous float.
    encoder.set_filter(png::Filter::Sub);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(&bytes).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

/// Decode a carrier for exactly `recipe`'s range in safe Rust: 8-bit RGBA of the carrier's
/// dimensions only, bounded by them, every float finite and every sample fraction in `[0, 1]`.
pub(crate) fn decode_carrier(png_bytes: &[u8], recipe: Recipe) -> Result<Passes, String> {
    let (Some([width, height]), Some([cw, ch])) = (recipe.picture(), recipe.dimensions()) else {
        return Err("the split recipe is outside the farm's bounds".into());
    };
    if !matches!(recipe.product, Product::Split { .. }) {
        return Err("the recipe is not a sample range".into());
    }
    if png_bytes.len() > MAX_RETURNED_BYTES {
        return Err(format!(
            "the carrier is {} bytes, above the {MAX_RETURNED_BYTES} byte cap",
            png_bytes.len()
        ));
    }
    let raw = cw as usize * ch as usize * 4;
    let mut options = png::DecodeOptions::default();
    options.set_ignore_text_chunk(true);
    options.set_ignore_iccp_chunk(true);
    let mut decoder = png::Decoder::new_with_options(std::io::Cursor::new(png_bytes), options);
    decoder.set_limits(png::Limits {
        bytes: raw + (1 << 20),
    });
    decoder.set_transformations(png::Transformations::IDENTITY);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    {
        let info = reader.info();
        if [info.width, info.height] != [cw, ch]
            || info.color_type != png::ColorType::Rgba
            || info.bit_depth != png::BitDepth::Eight
            || info.interlaced
        {
            return Err(format!(
                "the carrier is {}x{} {:?} {:?}, expected {cw}x{ch} 8-bit RGBA",
                info.width, info.height, info.color_type, info.bit_depth
            ));
        }
    }
    if reader.output_buffer_size() != Some(raw) {
        return Err("the carrier decodes to an unexpected size".into());
    }
    let mut bytes = vec![0u8; raw];
    reader.next_frame(&mut bytes).map_err(|e| e.to_string())?;
    let planes: Vec<f32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    let n = width as usize * height as usize;
    if let Some(index) = planes.iter().position(|v| !v.is_finite()) {
        return Err(format!(
            "the carrier's {} plane holds a non-finite value",
            PASSES[index / n].0
        ));
    }
    if planes[SAMPLE_PLANE * n..]
        .iter()
        .any(|f| !(0.0..=1.0 + FRACTION_SLACK).contains(f))
    {
        return Err("the carrier's sample fractions are outside [0, 1]".into());
    }
    Ok(Passes {
        width,
        height,
        samples: recipe.samples,
        planes,
    })
}

// --------------------------------------------------------------------------- //
// Combining ranges
// --------------------------------------------------------------------------- //

/// Merge sample ranges as Cycles' `ImageMerger` merges renders: every averaged pass is weighted
/// per pixel by the samples that pixel actually took in each range (the sample fraction times the
/// range's samples, which adaptive sampling makes per-pixel), and the merged sample fraction is
/// relative to the total. Scene-linear values only; nothing here is display-referred.
pub(crate) fn combine(ranges: &[Passes]) -> Result<Passes, String> {
    let first = ranges.first().ok_or("no sample ranges to combine")?;
    if ranges
        .iter()
        .any(|r| [r.width, r.height] != [first.width, first.height] || r.samples == 0)
    {
        return Err("the sample ranges differ in size or are empty".into());
    }
    let total: u32 = ranges
        .iter()
        .try_fold(0u32, |sum, r| sum.checked_add(r.samples))
        .ok_or("too many samples")?;
    let n = first.pixels();
    // Per-pixel samples taken, accumulated in range order as the merger does.
    let mut taken = vec![0f32; n];
    for range in ranges {
        for (sum, fraction) in taken.iter_mut().zip(range.plane(SAMPLE_PLANE)) {
            *sum += fraction * range.samples as f32;
        }
    }
    let mut planes = vec![0f32; n * PLANES];
    for range in ranges {
        let fractions = range.plane(SAMPLE_PLANE);
        for plane in 0..SAMPLE_PLANE {
            let out = &mut planes[plane * n..(plane + 1) * n];
            for (i, (out, value)) in out.iter_mut().zip(range.plane(plane)).enumerate() {
                // A pixel no range sampled has nothing to weigh; it stays zero.
                if taken[i] > 0.0 {
                    let layer = fractions[i] * range.samples as f32;
                    *out += value * (1.0 * layer / taken[i]);
                }
            }
        }
    }
    for (out, sum) in planes[SAMPLE_PLANE * n..].iter_mut().zip(&taken) {
        *out = sum / total as f32;
    }
    Ok(Passes {
        width: first.width,
        height: first.height,
        samples: total,
        planes,
    })
}

// --------------------------------------------------------------------------- //
// EXR (only files this machine writes)
// --------------------------------------------------------------------------- //

/// Write `passes` as a one-layer multilayer EXR the way Cycles' offline tools read it: channels
/// `BaSplit.<pass>.<channel>`, the layer's sample count in `cycles.BaSplit.samples`, and a zero
/// `Vector` pass (the denoiser requires one; it is only read for temporal denoising).
pub(crate) fn write_exr(path: &Path, passes: &Passes) -> Result<(), String> {
    use exr::prelude::*;
    let n = passes.pixels();
    if passes.planes.len() != n * PLANES {
        return Err("the passes do not match their size".into());
    }
    let mut list = SmallVec::<[AnyChannel<FlatSamples>; 4]>::new();
    for (index, (pass, channel)) in PASSES.iter().enumerate() {
        list.push(AnyChannel::new(
            format!("{LAYER}.{pass}.{channel}").as_str(),
            FlatSamples::F32(passes.plane(index).to_vec()),
        ));
    }
    for channel in ["X", "Y", "Z", "W"] {
        list.push(AnyChannel::new(
            format!("{LAYER}.Vector.{channel}").as_str(),
            FlatSamples::F32(vec![0.0; n]),
        ));
    }
    let mut attributes = LayerAttributes::default();
    attributes.other.insert(
        Text::from(format!("cycles.{LAYER}.samples").as_str()),
        AttributeValue::Text(Text::from(passes.samples.to_string().as_str())),
    );
    let layer = Layer::new(
        (passes.width as usize, passes.height as usize),
        attributes,
        Encoding::UNCOMPRESSED,
        AnyChannels::sort(list),
    );
    Image::from_layer(layer)
        .write()
        .to_file(path)
        .map_err(|e| e.to_string())
}

/// Every channel of a local EXR by its full name (`layer.pass.channel`), checked to be exactly
/// `[width, height]`.
fn read_exr(path: &Path, [width, height]: [u32; 2]) -> Result<Vec<(String, Vec<f32>)>, String> {
    let image = exr::prelude::read_all_flat_layers_from_file(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut channels = Vec::new();
    for layer in image.layer_data {
        if layer.size.0 != width as usize || layer.size.1 != height as usize {
            return Err(format!(
                "{} is {}x{}, expected {width}x{height}",
                path.display(),
                layer.size.0,
                layer.size.1
            ));
        }
        let prefix = layer.attributes.layer_name.map(|name| name.to_string());
        for channel in layer.channel_data.list {
            let name = channel.name.to_string();
            let name = match &prefix {
                Some(prefix) if !name.starts_with(&format!("{prefix}.")) => {
                    format!("{prefix}.{name}")
                }
                _ => name,
            };
            channels.push((name, channel.sample_data.values_as_f32().collect()));
        }
    }
    Ok(channels)
}

/// The [`PASSES`] of the one render layer in a Blender multilayer EXR, as [`Passes`].
fn passes_from_exr(path: &Path, picture: [u32; 2], samples: u32) -> Result<Passes, String> {
    let channels = read_exr(path, picture)?;
    let layers: Vec<&str> = channels
        .iter()
        .filter_map(|(name, _)| name.strip_suffix(".Combined.R"))
        .collect();
    let [layer] = layers[..] else {
        return Err(format!(
            "expected one render layer with a Combined pass, found {}",
            layers.len()
        ));
    };
    let find = |pass: &str, channel: &str| {
        let matches: Vec<&Vec<f32>> = channels
            .iter()
            .filter(|(name, _)| {
                name.strip_prefix(layer)
                    .and_then(|rest| rest.strip_prefix('.'))
                    .and_then(|rest| rest.strip_prefix(pass))
                    .and_then(|rest| rest.strip_prefix('.'))
                    .is_some_and(|rest| {
                        // One-channel passes are matched whatever Blender names the channel.
                        rest == channel || (pass == "Debug Sample Count" && !rest.contains('.'))
                    })
            })
            .map(|(_, values)| values)
            .collect();
        match matches[..] {
            [values] => Ok(values),
            _ => Err(format!(
                "the render wrote no single {pass}.{channel} channel (found {})",
                matches.len()
            )),
        }
    };
    let n = picture[0] as usize * picture[1] as usize;
    let mut planes = Vec::with_capacity(n * PLANES);
    for (pass, channel) in PASSES {
        planes.extend_from_slice(find(pass, channel)?);
    }
    Ok(Passes {
        width: picture[0],
        height: picture[1],
        samples,
        planes,
    })
}

// --------------------------------------------------------------------------- //
// Rendering one range (the shared primitive)
// --------------------------------------------------------------------------- //

/// Scene and view-layer settings changed for one call and restored, in the order they were
/// changed, on drop. Only values that differ are written either way. A Cycles setting the scene
/// never set (an add-on default) is unset again rather than written back, so the scene's data
/// is as it was.
struct Overrides<'a> {
    eng: &'a BlenderEngine,
    saved: Vec<(String, Value)>,
    /// Cycles property groups (`None`: the scene's, else a view layer's) and the properties
    /// that were unset before this call.
    unset: Vec<(Option<String>, &'static str)>,
}

/// The Cycles property group of the scene or of view layer `layer`.
fn cycles_group(layer: Option<&str>) -> Result<crate::handlers::asset::rna::R, String> {
    use crate::handlers::asset::rna::R;
    let scene = R::context()?.ptr("scene")?;
    match layer {
        None => scene.ptr("cycles"),
        Some(name) => scene
            .ptr("view_layers")?
            .named(name)?
            .ok_or_else(|| format!("no view layer {name}"))?
            .ptr("cycles"),
    }
}

impl<'a> Overrides<'a> {
    fn new(eng: &'a BlenderEngine) -> Self {
        Self {
            eng,
            saved: Vec::new(),
            unset: Vec::new(),
        }
    }

    /// Set a Cycles setting of the scene (`layer` None) or of a view layer.
    fn set_cycles(
        &mut self,
        layer: Option<&str>,
        prop: &'static str,
        value: Value,
    ) -> Result<(), CommandError> {
        use crate::handlers::asset::Handles;
        let path = match layer {
            None => format!("scene.cycles.{prop}"),
            Some(name) => layer_path(name, prop),
        };
        let known = self.saved.iter().any(|(saved, _)| *saved == path);
        if !known {
            let was_set = (|| {
                let _handles = Handles::acquire()?;
                let group = cycles_group(layer)?;
                blender_sys::rna::is_property_set(group.0, prop).map_err(|e| e.message)
            })()
            .map_err(|e| {
                CommandError::new(
                    ErrorCode::InvalidState,
                    format!("Cannot read {path} for a split range: {e}"),
                )
            })?;
            if !was_set {
                self.unset.push((layer.map(str::to_owned), prop));
            }
        }
        self.set(&path, value)
    }

    fn read(&self, path: &str) -> Result<Value, CommandError> {
        let raw = self.eng.rna_get_json(path).map_err(|e| {
            CommandError::new(
                ErrorCode::InvalidState,
                format!("Cannot read {path} for a split range: {}", e.message),
            )
        })?;
        serde_json::from_str(&raw).map_err(|e| internal(format!("{path} is not JSON: {e}")))
    }

    /// Restore `path` on drop even if only another setting's update changes it.
    fn keep(&mut self, path: &str) -> Result<(), CommandError> {
        if !self.saved.iter().any(|(saved, _)| saved == path) {
            let previous = self.read(path)?;
            self.saved.push((path.to_owned(), previous));
        }
        Ok(())
    }

    fn set(&mut self, path: &str, value: Value) -> Result<(), CommandError> {
        self.keep(path)?;
        if self.read(path)? == value {
            return Ok(());
        }
        self.eng
            .rna_set_any_json(path, &value.to_string())
            .map(|_| ())
            .map_err(|e| {
                CommandError::new(
                    ErrorCode::InvalidState,
                    format!("Cannot set {path} for a split range: {}", e.message),
                )
            })
    }
}

impl Drop for Overrides<'_> {
    fn drop(&mut self) {
        let unset: Vec<String> = self
            .unset
            .iter()
            .map(|(layer, prop)| match layer {
                None => format!("scene.cycles.{prop}"),
                Some(name) => layer_path(name, prop),
            })
            .collect();
        if !self.unset.is_empty()
            && let Ok(_handles) = crate::handlers::asset::Handles::acquire()
        {
            for (layer, prop) in &self.unset {
                if let Ok(group) = cycles_group(layer.as_deref()) {
                    let _ = blender_sys::rna::idprop_remove(group.0, prop);
                }
            }
        }
        for (path, value) in &self.saved {
            if unset.contains(path) {
                continue;
            }
            let current = self
                .eng
                .rna_get_json(path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
            if current.as_ref() != Some(value) {
                let _ = self.eng.rna_set_any_json(path, &value.to_string());
            }
        }
    }
}

/// The scene's view layers that render, by name.
fn rendered_layers() -> Result<Vec<String>, String> {
    use crate::handlers::asset::{Handles, rna::R};
    let _handles = Handles::acquire()?;
    let scene = R::context()?.ptr("scene")?;
    let mut names = Vec::new();
    for layer in scene.ptr("view_layers")?.items()? {
        if layer.boolean("use")? {
            names.push(layer.string("name")?);
        }
    }
    Ok(names)
}

fn layer_path(name: &str, property: &str) -> String {
    let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
    format!("scene.view_layers[\"{escaped}\"].cycles.{property}")
}

/// Render `recipe`'s sample range of `frame` into the fresh private `dir` and return its carrier.
///
/// The scene renders as itself with these changes, restored afterwards: Cycles' sample subset
/// selects the range of the recipe's total, the denoiser and compositor are off, the denoiser's
/// guide passes and the sample count pass are stored, and the native writer writes a 32-bit
/// lossless multilayer EXR, which is read back here and never leaves this machine.
pub(super) fn render_split_unit(
    eng: &BlenderEngine,
    recipe: Recipe,
    frame: i32,
    dir: &Path,
) -> Result<Vec<u8>, CommandError> {
    let (Product::Split { offset, total }, Some(picture)) = (recipe.product, recipe.picture())
    else {
        return Err(internal("A split unit needs a sample range recipe"));
    };
    let layers = rendered_layers().map_err(|e| {
        CommandError::new(
            ErrorCode::InvalidState,
            format!("Cannot read the view layers: {e}"),
        )
    })?;
    let [layer] = &layers[..] else {
        return Err(CommandError::new(
            ErrorCode::InvalidState,
            format!(
                "A split range renders exactly one view layer; this scene renders {}",
                layers.len()
            ),
        )
        .with_hint("Disable all but one view layer, or render the still without split."));
    };
    let passes = {
        let mut overrides = Overrides::new(eng);
        // Changing the media type re-derives the format's other settings: keep them all, in the
        // order Blender validates them, so they are restored in that order.
        for path in [
            "scene.render.image_settings.media_type",
            "scene.render.image_settings.file_format",
            "scene.render.image_settings.color_depth",
            "scene.render.image_settings.color_mode",
            "scene.render.image_settings.exr_codec",
        ] {
            overrides.keep(path)?;
        }
        for (path, value) in [
            (
                "scene.render.image_settings.media_type",
                json!("MULTI_LAYER_IMAGE"),
            ),
            (
                "scene.render.image_settings.file_format",
                json!("OPEN_EXR_MULTILAYER"),
            ),
            ("scene.render.image_settings.color_depth", json!("32")),
            ("scene.render.image_settings.exr_codec", json!("ZIP")),
            ("scene.render.use_compositing", json!(false)),
        ] {
            overrides.set(path, value)?;
        }
        for (prop, value) in [
            ("use_denoising", json!(false)),
            ("use_sample_subset", json!(true)),
            ("sample_offset", json!(offset)),
            ("sample_subset_length", json!(recipe.samples)),
        ] {
            overrides.set_cycles(None, prop, value)?;
        }
        for prop in ["denoising_store_passes", "pass_debug_sample_count"] {
            overrides.set_cycles(Some(layer), prop, json!(true))?;
        }
        overrides.set("scene.render.use_file_extension", json!(true))?;
        render_exr(eng, recipe, total, frame, dir)?;
        let file = find_anim_file(dir, FRAME_STEM, frame).ok_or_else(|| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!("The split render wrote no EXR for frame {frame}"),
            )
        })?;
        passes_from_exr(&file, picture, recipe.samples).map_err(|e| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!("The split render's passes are unusable: {e}"),
            )
        })?
    };
    encode_carrier(&passes).map_err(|e| internal(format!("Cannot encode the split range: {e}")))
}

/// One frame through Blender's native writer in the scene's (overridden) format, as
/// `render_sequence_run` renders a sequence frame, except that the PNG format is not forced.
fn render_exr(
    eng: &BlenderEngine,
    recipe: Recipe,
    total: u32,
    frame: i32,
    dir: &Path,
) -> Result<(), CommandError> {
    ensure_render_device(eng, None)?;
    let pattern = cpath(&dir.join("frame_####"))?;
    let opts = blender_sys::BaAnimOpts {
        filepath_pattern: pattern.as_ptr(),
        engine: std::ptr::null(),
        frame_start: frame,
        frame_end: frame,
        frame_step: 1,
        width: recipe.width as i32,
        height: recipe.height as i32,
        percentage: recipe.percentage as i32,
        samples: total as i32,
        simplify_subdiv: -1,
        // Negative: keep the scene's image format (here the multilayer EXR).
        png_compression: -1,
    };
    let mut result = blender_sys::BaAnimResult::default();
    let frames = [frame];
    // SAFETY: the pattern and the one-frame slice outlive this synchronous call; the callback
    // uses thread-local state only.
    let rc = unsafe {
        blender_sys::ba_render_frames(
            &opts,
            frames.as_ptr(),
            1,
            Some(on_farm_frame),
            std::ptr::null_mut(),
            &mut result,
        )
    };
    super::super::FRAME_MARKS.with(|marks| marks.borrow_mut().clear());
    if rc != blender_sys::BA_OK {
        return Err(render_err(last_shim_error(rc)));
    }
    check_freestyle_script_error()
}

// --------------------------------------------------------------------------- //
// Eligibility
// --------------------------------------------------------------------------- //

/// Why this scene's still cannot be split exactly, or `None`. Checked before the scene is sealed.
pub(super) fn blocker(total: u32) -> Option<&'static str> {
    use crate::handlers::asset::{Handles, rna::R};
    let scene = (|| -> Result<Option<&'static str>, String> {
        let _handles = Handles::acquire()?;
        let scene = R::context()?.ptr("scene")?;
        let render = scene.ptr("render")?;
        if render.boolean("use_compositing")? && scene.opt("compositing_node_group")?.is_some() {
            return Ok(Some("compositor"));
        }
        if render.boolean("use_sequencer")?
            && let Some(editor) = scene.opt("sequence_editor")?
            && editor.ptr("strips")?.len()? > 0
        {
            return Ok(Some("sequencer"));
        }
        if render.boolean("use_freestyle")? {
            return Ok(Some("freestyle"));
        }
        let cycles = scene.ptr("cycles")?;
        if cycles.boolean("use_sample_subset")? || cycles.num("time_limit")? != 0.0 {
            return Ok(Some("split_budget"));
        }
        Ok(None)
    })();
    match scene {
        Ok(Some(reason)) => return Some(reason),
        Ok(None) => {}
        Err(_) => return Some("split_unreadable"),
    }
    if rendered_layers().map_or(true, |layers| layers.len() != 1) {
        return Some("view_layers");
    }
    if total < 2 {
        return Some("split_samples");
    }
    None
}

/// The caller-facing warning for a split still that renders on the ordinary local path.
pub(super) fn local_warning(reason: &str) -> String {
    let why = match reason {
        "compositor" => {
            "the scene's compositor runs on the final image, which a split still does not \
             reproduce; disable compositing or render without split"
        }
        "sequencer" => "the sequencer's strips replace the render, so the still stays local",
        "freestyle" => "Freestyle strokes are drawn per render, so the still stays local",
        "view_layers" => {
            "a split still renders exactly one view layer; disable the others or render without \
             split"
        }
        "split_samples" => "a split still needs at least two samples",
        "split_budget" => "a scene with an existing sample subset or time limit cannot be split",
        "split_size" => {
            "the still's scene-linear passes exceed the farm's transfer bound (about 5.8 million \
             pixels)"
        }
        "split_unreadable" => "the scene's compositor and sequencer settings could not be read",
        _ => return render_plan::local_warning(reason),
    };
    format!("Rendered locally: {why}. `ba status` shows the farm's workers.")
}

// --------------------------------------------------------------------------- //
// The home lane and the run
// --------------------------------------------------------------------------- //

/// This actor's lane of a split still. `started` renders the home range while the worker renders
/// its own; `render` is the broker handing the worker's range home (the worker failed, yielded or
/// never took it); `verified` receives the worker's range after the broker checked it.
struct SplitLane<'a> {
    eng: &'a BlenderEngine,
    frame: i32,
    home: Recipe,
    worker: Recipe,
    dir: PathBuf,
    started: bool,
    home_passes: Option<Passes>,
    worker_passes: Option<Passes>,
    /// Whether the worker's range was rendered on this machine.
    worker_range_here: bool,
}

impl SplitLane<'_> {
    fn range(&self, recipe: Recipe) -> Result<Passes, CommandError> {
        if jobs::is_cancelled() {
            return Err(cancelled_render());
        }
        let dir = unique_path(&self.dir, "range");
        std::fs::create_dir(&dir).map_err(|e| {
            io_err(
                format!("Could not create {}: {e}", dir.display()),
                "Check free space in the session scratch directory.",
            )
        })?;
        let unit = Unit {
            ordinal: 0,
            frame: self.frame,
            recipe_index: 0,
        };
        let rendered = super::super::retry_cold_metal(recipe.device == Device::Metal, || {
            super::render_farm_unit(self.eng, recipe, unit, &dir)
        });
        let _ = std::fs::remove_dir_all(&dir);
        let carrier = rendered?;
        decode_carrier(&carrier, recipe)
            .map_err(|e| internal(format!("This machine's sample range is unusable: {e}")))
    }

    fn home_range(&mut self) -> Result<(), CommandError> {
        if self.home_passes.is_none() {
            self.home_passes = Some(self.range(self.home)?);
        }
        Ok(())
    }

    fn check(&self, unit: &Unit) -> Result<(), CommandError> {
        if unit.ordinal != 0 || unit.recipe_index != 0 || unit.frame != self.frame {
            return Err(internal(format!(
                "The farm asked for unit {} of frame {}, which this split still does not hold",
                unit.ordinal, unit.frame
            )));
        }
        Ok(())
    }
}

impl RenderLane for SplitLane<'_> {
    fn started(&mut self) -> Result<(), CommandError> {
        if !self.started {
            self.started = true;
            self.home_range()?;
        }
        Ok(())
    }

    fn render(&mut self, unit: Unit) -> Result<Vec<u8>, CommandError> {
        self.check(&unit)?;
        let passes = self.range(self.worker)?;
        self.worker_range_here = true;
        encode_carrier(&passes).map_err(|e| internal(format!("Cannot encode the range: {e}")))
    }

    fn verified(&mut self, unit: Unit, png: &[u8], _elapsed_ms: u64) -> Result<(), CommandError> {
        self.check(&unit)?;
        if self.worker_passes.is_some() {
            return Err(CommandError::new(
                ErrorCode::InvalidState,
                "Duplicate farm receipt",
            ));
        }
        let passes = decode_carrier(png, self.worker).map_err(|e| {
            CommandError::new(
                ErrorCode::ValidationError,
                format!("The worker's sample range is unusable: {e}"),
            )
            .with_hint("Nothing was published; retry the render.")
        })?;
        self.worker_passes = Some(passes);
        Ok(())
    }
}

/// The home's and the worker's ranges of `total` samples: the home takes the first
/// `max(1, total / 3)`, the worker the rest.
pub(crate) fn ranges(total: u32) -> Option<((u32, u32), (u32, u32))> {
    (total >= 2).then(|| {
        let home = (total / 3).max(1);
        ((0, home), (home, total - home))
    })
}

fn range_recipe(base: Recipe, (offset, samples): (u32, u32), total: u32) -> Recipe {
    Recipe {
        product: Product::Split { offset, total },
        samples,
        ..base
    }
}

/// The split recipes for a still's `base` (picture) recipe, or the local reason.
pub(super) fn recipes(base: Recipe) -> Result<(Recipe, Recipe), &'static str> {
    let total = base.samples;
    let (home, worker) = ranges(total).ok_or("split_samples")?;
    let home = range_recipe(base, home, total);
    let worker = range_recipe(base, worker, total);
    if home.dimensions().is_none() || worker.dimensions().is_none() {
        return Err("split_size");
    }
    Ok((home, worker))
}

/// Run a sealed split still. `None`: nothing was rendered and the ordinary local path renders
/// the still (the report says why).
pub(super) fn run(
    eng: &BlenderEngine,
    session: &str,
    scratch: &Path,
    frame: i32,
    (home, worker): (Recipe, Recipe),
    scene: &[u8],
    report: &mut Report,
) -> Result<Option<Still>, CommandError> {
    let started = Instant::now();
    let stage = TempDir(unique_path(scratch, "ba-farm-split"));
    std::fs::create_dir_all(stage.path()).map_err(|e| {
        io_err(
            format!("Cannot stage the split still: {e}"),
            "Check the session scratch directory.",
        )
    })?;
    if stage.path().to_string_lossy().contains('#') {
        return Err(invalid(
            "The session scratch directory contains '#', which Cycles' denoiser reads as a frame \
             number",
            "Move the session scratch directory to a path without '#'.",
        ));
    }
    let mut lane = SplitLane {
        eng,
        frame,
        home,
        worker,
        dir: stage.path().to_owned(),
        started: false,
        home_passes: None,
        worker_passes: None,
        worker_range_here: false,
    };
    // A remote still is never compared with a home frame.
    let spec = RunSpec {
        calibration: Calibration::Off,
        session: session.to_owned(),
        job: jobs::current_job_id(),
        recipe: worker,
        frames: vec![frame],
        chunk_size: 1,
        placement: Placement::Remote,
    };
    let remote = match render_plan::run(&spec, scene, &mut lane)? {
        // Nothing was leased. Unless this machine already rendered its range alongside the
        // upload, the ordinary local path renders the still.
        Outcome::Local(reason) => {
            render_plan::local_only(session, reason);
            report.local(
                reason,
                format!(
                    "Rendered locally: no worker took the split still's sample range ({reason}). \
                     `ba status` shows the farm's workers."
                ),
            );
            if lane.home_passes.is_none() {
                return Ok(None);
            }
            let passes = lane.range(worker)?;
            lane.worker_range_here = true;
            lane.worker_passes = Some(passes);
            None
        }
        Outcome::Remote(receipt) => Some(receipt),
        Outcome::HomeOnly(detail) => {
            report.home_only(detail);
            None
        }
        Outcome::Complete | Outcome::Mixed(_) => {
            return Err(CommandError::new(
                ErrorCode::InternalError,
                "The farm finished a split still without saying who rendered its range",
            )
            .with_hint("This is a farm protocol mismatch; update ba on both machines."));
        }
    };
    if jobs::is_cancelled() {
        return Err(cancelled_render());
    }
    // A client that never calls `started` still gets the home range, after the farm run.
    lane.home_range()?;
    let (Some(home_passes), Some(worker_passes)) =
        (lane.home_passes.take(), lane.worker_passes.take())
    else {
        return Err(CommandError::new(
            ErrorCode::BlenderError,
            "The farm run finished without the worker's sample range",
        )
        .with_hint("Only verified ranges are combined; retry the render."));
    };
    let remote = remote.filter(|_| !lane.worker_range_here);
    let merged = combine(&[home_passes, worker_passes])
        .map_err(|e| internal(format!("Cannot combine the sample ranges: {e}")))?;
    let denoised = denoise_enabled(eng);
    let png = finish(eng, merged, denoised, frame, stage.path())?;
    if jobs::is_cancelled() {
        return Err(cancelled_render());
    }
    let (Product::Split { total, .. }, Product::Split { offset, .. }) =
        (home.product, worker.product)
    else {
        unreachable!("split recipes");
    };
    let split = json!({
        "total_samples": total,
        "home_samples": [0, offset],
        "worker_samples": [offset, total],
        "worker_range_rendered_on": if remote.is_some() { "worker" } else { "home" },
        "combined": "scene_linear_sample_weighted",
        "denoised": denoised,
        "adaptive": rna_bool(eng, "scene.cycles.use_adaptive_sampling") == Some(true),
    });
    Ok(Some(Still {
        png,
        render_ms: started.elapsed().as_secs_f64() * 1000.0,
        remote,
        split: Some(split),
    }))
}

/// Whether a local render of this scene would denoise: the scene's and the view layer's switch.
fn denoise_enabled(eng: &BlenderEngine) -> bool {
    if rna_bool(eng, "scene.cycles.use_denoising") != Some(true) {
        return false;
    }
    match rendered_layers().as_deref() {
        Ok([layer]) => rna_bool(eng, &layer_path(layer, "use_denoising")) != Some(false),
        _ => false,
    }
}

/// Denoise the merged passes once, if the scene denoises, and colour-manage them once with the
/// scene's view settings; returns the final display PNG.
fn finish(
    eng: &BlenderEngine,
    merged: Passes,
    denoise: bool,
    frame: i32,
    dir: &Path,
) -> Result<Vec<u8>, CommandError> {
    let [width, height] = [merged.width, merged.height];
    let n = merged.pixels();
    let mut rgba: Vec<Vec<f32>> = (0..4).map(|p| merged.plane(p).to_vec()).collect();
    if denoise {
        let input = dir.join("merged.exr");
        let output = dir.join("denoised.exr");
        // Rows bottom to top, the order Cycles denoises its own render buffer in: the network
        // is not symmetric under a vertical flip, and in this order the result is exactly the
        // in-render denoise of the same samples.
        write_exr(&input, &merged.flipped())
            .map_err(|e| internal(format!("Cannot write the merged passes: {e}")))?;
        drop(merged);
        if jobs::is_cancelled() {
            return Err(cancelled_render());
        }
        eng.ccl_denoise(
            &input.to_string_lossy(),
            &output.to_string_lossy(),
            frame,
            frame,
            0,
            0.0,
            0.0,
            false,
        )
        .map_err(|e| {
            CommandError::new(
                ErrorCode::BlenderError,
                format!("Cycles could not denoise the combined still: {e}"),
            )
            .with_hint("Check the scene's denoiser settings, or render without split.")
        })?;
        let channels = read_exr(&output, [width, height])
            .map_err(|e| internal(format!("Cannot read the denoised still: {e}")))?;
        for (plane, channel) in ["R", "G", "B", "A"].iter().enumerate() {
            let name = format!("{LAYER}.Combined.{channel}");
            let (_, values) = channels
                .iter()
                .find(|(found, _)| *found == name)
                .ok_or_else(|| internal(format!("The denoised still has no {name}")))?;
            if values.len() != n {
                return Err(internal("The denoised still has the wrong size"));
            }
            // Back to rows top to bottom.
            rgba[plane] = values
                .chunks_exact(width as usize)
                .rev()
                .flatten()
                .copied()
                .collect();
        }
    }
    display_png(eng, &rgba, [width, height], dir)
}

/// Colour-manage scene-linear premultiplied RGBA planes (rows top to bottom) once, as Blender
/// saves a render: a temporary float image saved through Image.save_render with the scene's view
/// and display settings and its PNG colour mode. The image is removed again.
fn display_png(
    eng: &BlenderEngine,
    rgba: &[Vec<f32>],
    [width, height]: [u32; 2],
    dir: &Path,
) -> Result<Vec<u8>, CommandError> {
    use crate::handlers::asset::{
        Handles,
        rna::{Arg, R},
    };
    let (w, h) = (width as usize, height as usize);
    // Blender's pixels start at the bottom row.
    let mut pixels = Vec::with_capacity(w * h * 4);
    for y in (0..h).rev() {
        for x in 0..w {
            let i = y * w + x;
            pixels.extend(rgba.iter().map(|plane| plane[i]));
        }
    }
    let fail = |e: String| {
        CommandError::new(
            ErrorCode::BlenderError,
            format!("Cannot colour-manage the split still: {e}"),
        )
    };
    let path = dir.join("display.png");
    let saved = (|| -> Result<(), CommandError> {
        let handles = Handles::acquire().map_err(fail)?;
        let images = R::data().and_then(|d| d.ptr("images")).map_err(fail)?;
        let image = images
            .make(
                "new",
                &[
                    Arg::Str("ba-split-still"),
                    Arg::Num(width as f64),
                    Arg::Num(height as f64),
                    Arg::Bool(true),
                    Arg::Bool(true),
                ],
            )
            .map_err(fail)?;
        // Removed whatever happens next.
        struct Remove(R, R);
        impl Drop for Remove {
            fn drop(&mut self) {
                let _ = self.0.exec("remove", &[Arg::Ptr(self.1)]);
            }
        }
        let _remove = Remove(images, image);
        image.set_pixels(&mut pixels).map_err(fail)?;
        let name = image.string("name").map_err(fail)?;
        let result = eng
            .image_save(&name, &path, "PNG")
            .map_err(|e| fail(e.message));
        drop(_remove);
        drop(handles);
        result
    })();
    saved?;
    let png = std::fs::read(&path).map_err(|e| {
        io_err(
            format!("Could not read the split still: {e}"),
            "Check free space in the session scratch directory.",
        )
    })?;
    if rna_str(eng, "scene.render.image_settings.file_format").as_deref() != Some("PNG") {
        return Err(internal(
            "The scene's output format changed during the split still",
        ));
    }
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passes(width: u32, height: u32, samples: u32, f: impl Fn(usize, usize) -> f32) -> Passes {
        let n = (width * height) as usize;
        Passes {
            width,
            height,
            samples,
            planes: (0..n * PLANES).map(|i| f(i / n, i % n)).collect(),
        }
    }

    fn split(offset: u32, samples: u32, total: u32, [width, height]: [u32; 2]) -> Recipe {
        Recipe {
            product: Product::Split { offset, total },
            device: Device::Cpu,
            width,
            height,
            percentage: 100,
            samples,
        }
    }

    #[test]
    fn the_home_takes_a_third_and_the_worker_the_rest() {
        assert_eq!(ranges(1), None);
        assert_eq!(ranges(2), Some(((0, 1), (1, 1))));
        assert_eq!(ranges(3), Some(((0, 1), (1, 2))));
        assert_eq!(ranges(128), Some(((0, 42), (42, 86))));
        for total in 2..300 {
            let ((a, home), (offset, worker)) = ranges(total).unwrap();
            assert_eq!((a, offset, home + worker), (0, home, total));
            assert!(home >= 1 && worker >= 1);
        }
    }

    #[test]
    fn a_carrier_round_trips_every_float_bit_for_bit() {
        let values = [0.0, -0.0, 1.0, 0.18, 1e-30, 3.4e38, -2.5, f32::MIN_POSITIVE];
        let range = passes(5, 3, 7, |plane, i| {
            if plane == SAMPLE_PLANE {
                (i as f32) / 15.0
            } else {
                values[(plane + i) % values.len()]
            }
        });
        let recipe = split(4, 7, 11, [5, 3]);
        let carrier = encode_carrier(&range).unwrap();
        let back = decode_carrier(&carrier, recipe).unwrap();
        assert_eq!(
            back.planes.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            range.planes.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
        );
        assert_eq!((back.width, back.height, back.samples), (5, 3, 7));
    }

    #[test]
    fn a_carrier_for_another_size_layout_or_value_range_is_refused() {
        let range = passes(
            4,
            4,
            2,
            |plane, _| if plane == SAMPLE_PLANE { 1.0 } else { 0.5 },
        );
        let carrier = encode_carrier(&range).unwrap();
        // Another picture size, or a picture-sized image.
        assert!(decode_carrier(&carrier, split(0, 2, 4, [4, 5])).is_err());
        let rgba =
            ba_imaging::encode_png_rgba8(4, 4, &[9; 64], ba_imaging::PngChannels::Rgba).unwrap();
        assert!(decode_carrier(&rgba, split(0, 2, 4, [4, 4])).is_err());
        // RGB of the carrier's size.
        let rows = 4 * SPLIT_PLANES;
        let rgb = ba_imaging::encode_png_rgba8(
            4,
            rows,
            &vec![0; (16 * rows) as usize],
            ba_imaging::PngChannels::Rgb,
        )
        .unwrap();
        assert!(decode_carrier(&rgb, split(0, 2, 4, [4, 4])).is_err());
        // Not a sample-range recipe.
        let mut picture = split(0, 2, 4, [4, 4]);
        picture.product = Product::Sequence;
        assert!(decode_carrier(&carrier, picture).is_err());
        // Non-finite values and impossible sample fractions.
        for (plane, value) in [
            (0, f32::NAN),
            (5, f32::INFINITY),
            (SAMPLE_PLANE, 1.5),
            (SAMPLE_PLANE, -0.1),
        ] {
            let bad = passes(4, 4, 2, |p, i| {
                if p == plane && i == 3 {
                    value
                } else if p == SAMPLE_PLANE {
                    1.0
                } else {
                    0.5
                }
            });
            let error =
                decode_carrier(&encode_carrier(&bad).unwrap(), split(0, 2, 4, [4, 4])).unwrap_err();
            assert!(!error.is_empty());
        }
        // Truncated bytes.
        assert!(decode_carrier(&carrier[..carrier.len() / 2], split(0, 2, 4, [4, 4])).is_err());
    }

    #[test]
    fn ranges_combine_by_the_samples_each_pixel_took() {
        // Uniform sampling: a 1-sample range and a 3-sample range weigh 1:3.
        let a = passes(2, 1, 1, |p, _| if p == SAMPLE_PLANE { 1.0 } else { 4.0 });
        let b = passes(2, 1, 3, |p, _| if p == SAMPLE_PLANE { 1.0 } else { 8.0 });
        let merged = combine(&[a, b]).unwrap();
        assert_eq!(merged.samples, 4);
        assert_eq!(merged.plane(0), &[7.0, 7.0]);
        assert_eq!(merged.plane(SAMPLE_PLANE), &[1.0, 1.0]);
        // Adaptive: pixel 1 stopped after half of range b's samples.
        let a = passes(2, 1, 2, |_, _| 1.0);
        let b = passes(2, 1, 4, |p, i| match (p, i) {
            (SAMPLE_PLANE, 0) => 1.0,
            (SAMPLE_PLANE, _) => 0.5,
            _ => 4.0,
        });
        let merged = combine(&[a, b]).unwrap();
        // Pixel 0: (2*1 + 4*4) / 6 = 3; pixel 1: (2*1 + 2*4) / 4 = 2.5.
        assert_eq!(merged.plane(3), &[3.0, 2.5]);
        assert_eq!(merged.plane(SAMPLE_PLANE), &[1.0, 4.0 / 6.0]);
        // Mismatched sizes are refused.
        let c = passes(1, 2, 1, |_, _| 1.0);
        let d = passes(2, 1, 1, |_, _| 1.0);
        assert!(combine(&[c, d]).is_err());
    }

    #[test]
    fn the_merged_exr_carries_the_denoiser_layout_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("merged.exr");
        let range = passes(3, 2, 9, |plane, i| plane as f32 + i as f32 / 10.0);
        write_exr(&path, &range).unwrap();
        let channels = read_exr(&path, [3, 2]).unwrap();
        let names: Vec<&str> = channels.iter().map(|(name, _)| name.as_str()).collect();
        for channel in [
            "BaSplit.Combined.A",
            "BaSplit.Denoising Normal.Z",
            "BaSplit.Denoising Albedo.R",
            "BaSplit.Vector.W",
        ] {
            assert!(names.contains(&channel), "{names:?}");
        }
        let back = passes_from_exr(&path, [3, 2], 9).unwrap();
        assert_eq!(back, range);
        assert!(read_exr(&path, [2, 3]).is_err());
        let image = exr::meta::MetaData::read_from_file(&path, false).unwrap();
        let samples = image.headers[0]
            .own_attributes
            .other
            .get(&exr::meta::attribute::Text::from("cycles.BaSplit.samples"))
            .cloned();
        assert!(
            matches!(samples, Some(exr::meta::attribute::AttributeValue::Text(ref t)) if *t == *"9"),
            "{samples:?}"
        );
    }
}

/// The data path with real CPU Blender: real ranges through the shared primitive, the real
/// handler, the real sealed export, Cycles' merge and denoiser; only the broker is scripted.
#[cfg(test)]
mod blender {
    use super::*;
    use crate::CommandContext;
    use crate::handlers::asset::{
        Handles,
        rna::{Arg, R},
    };
    use ba_protocol::farm::{FarmClient, RemoteReceipt};
    use std::{cell::Cell, rc::Rc};

    const FRAME: i32 = 1;
    const SIZE: [u32; 2] = [64, 48];

    /// What the scripted broker does with a split still.
    #[derive(Clone)]
    enum Script {
        /// The worker renders its range (these carrier bytes) while home renders its own.
        Worker(Vec<u8>),
        /// The worker failed: home renders the worker's range inside the run.
        WorkerFailed,
        /// Nothing was leased before the upload: the ordinary local path renders.
        Declined,
        /// Nothing was leased, but home's range was already rendered alongside the upload.
        DeclinedAfterStart,
    }

    struct Broker(Script, Rc<Cell<usize>>);

    impl FarmClient for Broker {
        fn available(&self, _: &str) -> bool {
            true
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
            assert_eq!(spec.frames, [FRAME]);
            assert!(matches!(spec.recipe.product, Product::Split { .. }));
            assert!(scene.starts_with(b"BLENDER"));
            let unit = Unit {
                ordinal: 0,
                frame: FRAME,
                recipe_index: 0,
            };
            match &self.0 {
                Script::Declined => Ok(Outcome::Local("worker_unavailable")),
                Script::DeclinedAfterStart => {
                    lane.started()?;
                    Ok(Outcome::Local("worker_unavailable"))
                }
                Script::WorkerFailed => {
                    lane.started()?;
                    let carrier = lane.render(unit)?;
                    lane.verified(unit, &carrier, 3)?;
                    Ok(Outcome::HomeOnly(json!({"reason": "worker_failed"})))
                }
                Script::Worker(carrier) => {
                    lane.started()?;
                    lane.verified(unit, carrier, 9)?;
                    Ok(Outcome::Remote(RemoteReceipt {
                        device: Device::Optix,
                        worker: "cd".repeat(32),
                        exact: false,
                    }))
                }
            }
        }
    }

    /// A small lit scene with shadows and bounce light, so every sample range is noisy.
    fn build(engine: &BlenderEngine) {
        engine
            .file_reset(SIZE[0] as i32, SIZE[1] as i32, 1, 24)
            .unwrap();
        for (path, value) in [
            ("scene.render.engine", "CYCLES"),
            ("scene.cycles.device", "CPU"),
            ("scene.render.image_settings.file_format", "PNG"),
            ("scene.render.image_settings.color_depth", "8"),
            ("scene.render.image_settings.color_mode", "RGBA"),
        ] {
            engine.rna_set_str(path, value).unwrap();
        }
        engine
            .rna_set_bool("scene.cycles.use_adaptive_sampling", false)
            .unwrap();
        engine
            .rna_set_bool("scene.cycles.use_denoising", false)
            .unwrap();
        engine
            .op_call_json(
                "MESH_OT_primitive_uv_sphere_add",
                r#"{"radius": 1.0, "location": [0, 0, 0]}"#,
                None,
            )
            .unwrap();
        engine
            .op_call_json(
                "MESH_OT_primitive_plane_add",
                r#"{"size": 12.0, "location": [0, 0, -1]}"#,
                None,
            )
            .unwrap();
        let _scope = Handles::acquire().unwrap();
        let main = R::data().unwrap();
        let link = |object: R| {
            R::context()
                .and_then(|c| c.ptr("scene")?.ptr("collection")?.ptr("objects"))
                .unwrap()
                .exec("link", &[Arg::Ptr(object)])
                .unwrap();
        };
        let light = main
            .ptr("lights")
            .unwrap()
            .make("new", &[Arg::Str("Key"), Arg::Str("POINT")])
            .unwrap();
        light.write("energy", Arg::Num(2500.0)).unwrap();
        let lamp = main
            .ptr("objects")
            .unwrap()
            .make("new", &[Arg::Str("Key"), Arg::Ptr(light)])
            .unwrap();
        lamp.write("location", Arg::Array(&[3.0, -3.0, 4.0]))
            .unwrap();
        link(lamp);
        let data = main
            .ptr("cameras")
            .unwrap()
            .make("new", &[Arg::Str("Shot")])
            .unwrap();
        let camera = main
            .ptr("objects")
            .unwrap()
            .make("new", &[Arg::Str("Shot"), Arg::Ptr(data)])
            .unwrap();
        camera
            .write("location", Arg::Array(&[0.0, -7.0, 2.5]))
            .unwrap();
        camera
            .write("rotation_euler", Arg::Array(&[1.2, 0.0, 0.0]))
            .unwrap();
        link(camera);
        drop(_scope);
        super::super::super::set_camera_pointer(engine, "scene.camera", Some("Shot")).unwrap();
    }

    /// The settings a split range changes, as the scene holds them.
    fn settings(engine: &BlenderEngine) -> Vec<(String, String)> {
        let layer = rendered_layers().unwrap().remove(0);
        [
            "scene.render.image_settings.media_type",
            "scene.render.image_settings.file_format",
            "scene.render.image_settings.color_depth",
            "scene.render.image_settings.color_mode",
            "scene.render.image_settings.exr_codec",
            "scene.render.use_compositing",
            "scene.cycles.use_denoising",
            "scene.cycles.use_sample_subset",
            "scene.cycles.sample_offset",
            "scene.cycles.sample_subset_length",
            "scene.cycles.samples",
            "scene.render.resolution_x",
            "scene.render.resolution_percentage",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain([
            layer_path(&layer, "denoising_store_passes"),
            layer_path(&layer, "pass_debug_sample_count"),
        ])
        .map(|path| {
            let value = engine.rna_get_json(&path).unwrap();
            (path, value)
        })
        .collect()
    }

    fn params(split: bool, samples: u32, path: &Path) -> Value {
        let mut params = json!({"frame": FRAME, "width": SIZE[0], "height": SIZE[1],
                                "samples": samples, "attach": "none", "path": path});
        if split {
            params["farm"] = json!("split");
        }
        params
    }

    /// render.frame through the real handler with `script` as the broker: the result, how
    /// often the broker ran, and the published RGBA8 pixels.
    fn frame(
        engine: &BlenderEngine,
        script: Option<Script>,
        samples: u32,
        dir: &Path,
        name: &str,
    ) -> (Result<Value, CommandError>, usize, Option<Vec<u8>>) {
        let calls = Rc::new(Cell::new(0));
        let mut state = crate::SessionState::new("farm-split");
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
        let path = dir.join(name);
        let split = script.is_some();
        if let Some(script) = script {
            render_plan::install(Some(Box::new(Broker(script, calls.clone()))));
        }
        let result = super::super::super::handle_frame(&mut ctx, &params(split, samples, &path));
        render_plan::install(None);
        let pixels = result.as_ref().ok().map(|_| {
            let (w, h, pixels) = ba_imaging::decode_rgba8(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!([w, h], SIZE);
            pixels
        });
        (result, calls.get(), pixels)
    }

    /// (max, mean) absolute difference of two RGBA8 images.
    fn difference(a: &[u8], b: &[u8]) -> (u8, f64) {
        assert_eq!(a.len(), b.len());
        let mut max = 0;
        let mut sum = 0u64;
        for (x, y) in a.iter().zip(b) {
            let d = x.abs_diff(*y);
            max = max.max(d);
            sum += u64::from(d);
        }
        (max, sum as f64 / a.len() as f64)
    }

    /// The worker's range of a `samples`-sample still, rendered here through the primitive.
    fn worker_carrier(engine: &BlenderEngine, samples: u32, dir: &Path) -> (Recipe, Vec<u8>) {
        let base = render_plan::recipe(
            Product::Sequence,
            Device::Cpu,
            SIZE[0] as i32,
            SIZE[1] as i32,
            100,
            samples as i32,
        )
        .unwrap();
        let (_, worker) = recipes(base).unwrap();
        let unit = Unit {
            ordinal: 0,
            frame: FRAME,
            recipe_index: 0,
        };
        let scratch = dir.join(format!("worker-{samples}"));
        let carrier = super::super::render_farm_unit(engine, worker, unit, &scratch).unwrap();
        (worker, carrier)
    }

    #[test]
    fn a_split_still_is_the_local_render_sample_for_sample() {
        blender_sys::shared_engine(|engine| {
            let dir = tempfile::tempdir().unwrap();
            build(engine);
            let before = settings(engine);
            let digest = || {
                crate::shots::scene_digest(engine, dir.path(), &["Shot".to_owned()])
                    .unwrap()
                    .global
            };
            let (local, _, local_pixels) = frame(engine, None, 16, dir.path(), "local.png");
            local.unwrap();
            let local_pixels = local_pixels.unwrap();
            let (recipe, carrier) = worker_carrier(engine, 16, dir.path());
            // After the first range (which fixes an empty output colour-space name, as any
            // non-PNG render.frame does), a split leaves the render-relevant data as it was.
            let rendered = digest();
            assert_eq!(recipe.dimensions(), Some([64, 48 * SPLIT_PLANES]));
            let worker = decode_carrier(&carrier, recipe).unwrap();
            assert!(worker.plane(SAMPLE_PLANE).iter().all(|f| *f == 1.0));
            assert_eq!(settings(engine), before, "a range left the scene changed");

            let (result, calls, pixels) = frame(
                engine,
                Some(Script::Worker(carrier)),
                16,
                dir.path(),
                "split.png",
            );
            let result = result.unwrap();
            assert_eq!(calls, 1);
            assert_eq!(
                settings(engine),
                before,
                "the split still left the scene changed"
            );
            assert_eq!(
                digest(),
                rendered,
                "the split still changed the scene's digest"
            );
            assert_eq!(result["farm"]["rendered_on"], "split", "{result}");
            assert_eq!(result["farm"]["device"], "MIXED");
            assert_eq!(result["farm"]["devices"]["worker"], "OPTIX");
            assert_eq!(result["farm"]["split"]["worker_samples"], json!([5, 16]));
            let (max, mean) = difference(&pixels.unwrap(), &local_pixels);
            eprintln!("split vs local, 16 samples, no denoise: max {max}, mean {mean:.4}");
            // The same 16 samples, merged in scene-linear: only float rounding and dither.
            assert!(max <= 1 && mean < 0.25, "max {max}, mean {mean}");
            engine
                .rna_set_any_json("scene.render.dither_intensity", "0")
                .unwrap();
            let (_, _, undithered) = frame(engine, None, 16, dir.path(), "local0.png");
            let (_, carrier) = worker_carrier(engine, 16, dir.path());
            let (_, _, split0) = frame(
                engine,
                Some(Script::Worker(carrier)),
                16,
                dir.path(),
                "split0.png",
            );
            let (max, mean) = difference(&split0.unwrap(), &undithered.unwrap());
            eprintln!("without dither: max {max}, mean {mean:.4}");
            assert_eq!(max, 0);

            // The alley's view: AgX with a look, plus a transparent film (straight alpha out).
            engine
                .rna_set_str("scene.view_settings.view_transform", "AgX")
                .unwrap();
            engine
                .rna_set_str("scene.view_settings.look", "AgX - Medium High Contrast")
                .unwrap();
            engine
                .rna_set_any_json("scene.view_settings.exposure", "0.5")
                .unwrap();
            engine
                .rna_set_bool("scene.render.film_transparent", true)
                .unwrap();
            let (_, _, local_agx) = frame(engine, None, 16, dir.path(), "agx.png");
            let (_, carrier) = worker_carrier(engine, 16, dir.path());
            let (_, _, split_agx) = frame(
                engine,
                Some(Script::Worker(carrier)),
                16,
                dir.path(),
                "agx-split.png",
            );
            let (local_agx, split_agx) = (local_agx.unwrap(), split_agx.unwrap());
            assert!(
                local_agx.as_chunks::<4>().0.iter().any(|p| p[3] < 255),
                "the film is not transparent"
            );
            let (max, mean) = difference(&split_agx, &local_agx);
            eprintln!("AgX look, exposure, transparent film: max {max}, mean {mean:.4}");
            assert_eq!(max, 0);
            engine
                .rna_set_bool("scene.render.film_transparent", false)
                .unwrap();

            // In scene-linear the merged ranges are the one-range render to float rounding.
            let base =
                render_plan::recipe(Product::Sequence, Device::Cpu, 64, 48, 100, 16).unwrap();
            let (home, worker) = recipes(base).unwrap();
            let whole = range_recipe(base, (0, 16), 16);
            let unit = Unit {
                ordinal: 0,
                frame: FRAME,
                recipe_index: 0,
            };
            let [home, worker, whole] = [home, worker, whole].map(|recipe| {
                let scratch = dir.path().join(format!("range-{}", recipe.samples));
                let carrier =
                    super::super::render_farm_unit(engine, recipe, unit, &scratch).unwrap();
                decode_carrier(&carrier, recipe).unwrap()
            });
            assert_ne!(
                home.plane(0),
                worker.plane(0),
                "the ranges are not disjoint"
            );
            let merged = combine(&[home, worker]).unwrap();
            let mut worst = 0f32;
            for plane in 0..SAMPLE_PLANE {
                for (a, b) in merged.plane(plane).iter().zip(whole.plane(plane)) {
                    worst = worst.max((a - b).abs() / b.abs().max(1e-2));
                }
            }
            eprintln!("merged vs one 16-sample range: worst relative error {worst:e}");
            assert!(worst < 1e-4, "{worst}");

            // Fewer samples look different: the comparison above is not vacuous.
            let (_, _, noisy) = frame(engine, None, 2, dir.path(), "noisy.png");
            let (max, _) = difference(&noisy.unwrap(), &local_pixels);
            assert!(
                max > 8,
                "a 2-sample render should be visibly noisier ({max})"
            );
        });
    }

    #[test]
    fn a_denoised_split_still_denoises_once_after_combining() {
        blender_sys::shared_engine(|engine| {
            let dir = tempfile::tempdir().unwrap();
            build(engine);
            engine
                .rna_set_bool("scene.cycles.use_denoising", true)
                .unwrap();
            // Without dither the 8-bit result is deterministic, so it can be compared exactly.
            engine
                .rna_set_any_json("scene.render.dither_intensity", "0")
                .unwrap();
            let before = settings(engine);
            let (local, _, local_pixels) = frame(engine, None, 8, dir.path(), "local.png");
            local.unwrap();
            let local_pixels = local_pixels.unwrap();
            let (_, carrier) = worker_carrier(engine, 8, dir.path());
            let (result, _, pixels) = frame(
                engine,
                Some(Script::Worker(carrier)),
                8,
                dir.path(),
                "split.png",
            );
            let result = result.unwrap();
            assert_eq!(settings(engine), before);
            let pixels = pixels.unwrap();
            let (max, mean) = difference(&pixels, &local_pixels);
            eprintln!("denoised split vs denoised local, 8 samples: max {max}, mean {mean:.4}");
            // Denoised once from the merged samples, as the local render denoises its own.
            assert!(max <= 1 && mean < 0.01, "max {max}, mean {mean}: {result}");
            // Not the noisy merge: denoising ran.
            engine
                .rna_set_bool("scene.cycles.use_denoising", false)
                .unwrap();
            let (_, _, raw) = frame(engine, None, 8, dir.path(), "raw.png");
            let (max, _) = difference(&raw.unwrap(), &pixels);
            assert!(
                max > 8,
                "the denoised split equals the noisy render ({max})"
            );
        });
    }

    #[test]
    fn a_failed_worker_range_renders_here_and_is_not_reported_remote() {
        blender_sys::shared_engine(|engine| {
            let dir = tempfile::tempdir().unwrap();
            build(engine);
            let (_, _, local_pixels) = frame(engine, None, 6, dir.path(), "local.png");
            let (result, calls, pixels) = frame(
                engine,
                Some(Script::WorkerFailed),
                6,
                dir.path(),
                "split.png",
            );
            let result = result.unwrap();
            assert_eq!(calls, 1);
            assert_eq!(result["farm"]["rendered_on"], "home", "{result}");
            assert!(result["farm"].get("worker").is_none());
            assert_eq!(result["device"], "CPU");
            assert_eq!(result["farm_ineligibility"]["reason"], "worker_failed");
            let (max, _) = difference(&pixels.unwrap(), &local_pixels.unwrap());
            assert!(max <= 2, "{max}");

            // Declined after home's range rendered: finished here, honestly local.
            let (result, _, pixels) = frame(
                engine,
                Some(Script::DeclinedAfterStart),
                6,
                dir.path(),
                "late.png",
            );
            let result = result.unwrap();
            assert_eq!(result["farm"]["rendered_on"], "home", "{result}");
            assert_eq!(result["farm_ineligibility"]["reason"], "worker_unavailable");
            assert!(pixels.is_some());
            // Declined before anything rendered: the ordinary local path.
            let (result, calls, _) = frame(
                engine,
                Some(Script::Declined),
                6,
                dir.path(),
                "declined.png",
            );
            let result = result.unwrap();
            assert_eq!(calls, 1);
            assert_eq!(result["farm"]["dispatched"], false, "{result}");
        });
    }

    #[test]
    fn a_compositor_scene_stays_local_before_export() {
        blender_sys::shared_engine(|engine| {
            let dir = tempfile::tempdir().unwrap();
            build(engine);
            {
                let _scope = Handles::acquire().unwrap();
                let tree = R::data()
                    .unwrap()
                    .ptr("node_groups")
                    .unwrap()
                    .make(
                        "new",
                        &[Arg::Str("Neon halation"), Arg::Str("CompositorNodeTree")],
                    )
                    .unwrap();
                let scene = R::context().unwrap().ptr("scene").unwrap();
                scene.set_ptr("compositing_node_group", Some(tree)).unwrap();
                scene
                    .ptr("render")
                    .unwrap()
                    .set_bool("use_compositing", true)
                    .unwrap();
            }
            let (worker, _) = (Script::WorkerFailed, ());
            let (result, calls, _) = frame(engine, Some(worker), 4, dir.path(), "comp.png");
            let result = result.unwrap();
            assert_eq!(calls, 0, "a compositor scene was dispatched");
            assert_eq!(result["farm_ineligibility"]["reason"], "compositor");
            let warning = result["warnings"][0].as_str().unwrap();
            assert!(warning.contains("compositor"), "{warning}");
            // A single sample cannot be split.
            build(engine);
            let (result, calls, _) =
                frame(engine, Some(Script::WorkerFailed), 1, dir.path(), "one.png");
            assert_eq!(calls, 0);
            assert_eq!(
                result.unwrap()["farm_ineligibility"]["reason"],
                "split_samples"
            );
        });
    }

    /// With adaptive sampling each range stops pixels early by itself; the per-pixel weighting
    /// here must be Cycles' own merge of the same two ranges.
    #[test]
    fn adaptive_ranges_combine_as_cycles_merges_them() {
        blender_sys::shared_engine(|engine| {
            let dir = tempfile::tempdir().unwrap();
            build(engine);
            engine
                .rna_set_bool("scene.cycles.use_adaptive_sampling", true)
                .unwrap();
            engine
                .rna_set_any_json("scene.cycles.adaptive_threshold", "0.2")
                .unwrap();
            engine
                .rna_set_any_json("scene.cycles.adaptive_min_samples", "2")
                .unwrap();
            let base =
                render_plan::recipe(Product::Sequence, Device::Cpu, 64, 48, 100, 48).unwrap();
            let (home, worker) = recipes(base).unwrap();
            let unit = Unit {
                ordinal: 0,
                frame: FRAME,
                recipe_index: 0,
            };
            let ranges: Vec<Passes> = [home, worker]
                .into_iter()
                .enumerate()
                .map(|(i, recipe)| {
                    let scratch = dir.path().join(format!("range-{i}"));
                    let carrier =
                        super::super::render_farm_unit(engine, recipe, unit, &scratch).unwrap();
                    decode_carrier(&carrier, recipe).unwrap()
                })
                .collect();
            let stopped = ranges[1]
                .plane(SAMPLE_PLANE)
                .iter()
                .filter(|f| **f < 1.0)
                .count();
            assert!(stopped > 0, "adaptive sampling stopped no pixel early");
            let ours = combine(&ranges).unwrap();
            let inputs: Vec<String> = ranges
                .iter()
                .enumerate()
                .map(|(i, range)| {
                    let path = dir.path().join(format!("in{i}.exr"));
                    write_exr(&path, range).unwrap();
                    path.to_string_lossy().into_owned()
                })
                .collect();
            let merged = dir.path().join("merged.exr");
            engine
                .ccl_merge(&inputs, &merged.to_string_lossy())
                .unwrap();
            let native = passes_from_exr(&merged, SIZE, 48).unwrap();
            let mut worst = 0f32;
            for (a, b) in ours.planes.iter().zip(&native.planes) {
                worst = worst.max((a - b).abs() / b.abs().max(1e-3));
            }
            eprintln!("adaptive: {stopped} pixels stopped early; worst relative error {worst:e}");
            assert!(worst < 1e-5, "{worst}");
            // And the merged result denoises through Cycles' offline denoiser.
            engine
                .rna_set_bool("scene.cycles.use_denoising", true)
                .unwrap();
            let png = finish(engine, ours, true, FRAME, dir.path()).unwrap();
            let (w, h, _) = ba_imaging::decode_rgba8(&png).unwrap();
            assert_eq!([w, h], SIZE);
        });
    }
}
