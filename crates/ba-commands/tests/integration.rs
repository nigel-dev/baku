//! Consolidated integration test binary for `ba-commands`.
//!
//! Combining all integration test modules into a single test crate avoids linking ~170
//! separate ~122 MiB executables (~19 GiB per worktree). Tests that initialise a standalone
//! `BlenderEngine` or mutate process-wide env/cwd isolate themselves via
//! `support::in_fresh_process` under `cargo test` (and run inline under `cargo nextest`).

mod support;

#[cfg(feature = "script")]
#[path = "addon_bvh.rs"]
mod addon_bvh;
#[cfg(feature = "script")]
#[path = "addon_poselib.rs"]
mod addon_poselib;
#[cfg(feature = "script")]
#[path = "addon_svg.rs"]
mod addon_svg;
#[cfg(feature = "script")]
#[path = "addon_uv_layout.rs"]
mod addon_uv_layout;
#[cfg(feature = "script")]
#[path = "animated_writes_match_stock.rs"]
mod animated_writes_match_stock;
#[cfg(feature = "script")]
#[path = "asset_library.rs"]
mod asset_library;
#[cfg(feature = "script")]
#[path = "astra_remediation_r2.rs"]
mod astra_remediation_r2;
#[cfg(feature = "script")]
#[path = "audit_bpy_types.rs"]
mod audit_bpy_types;
#[cfg(feature = "script")]
#[path = "audit_fit_blank_build.rs"]
mod audit_fit_blank_build;
#[cfg(feature = "script")]
#[path = "bl_ops_b1.rs"]
mod bl_ops_b1;
#[cfg(feature = "script")]
#[path = "bl_ops_b2.rs"]
mod bl_ops_b2;
#[cfg(feature = "script")]
#[path = "bl_ops_b3.rs"]
mod bl_ops_b3;
#[cfg(feature = "script")]
#[path = "bl_ops_b4.rs"]
mod bl_ops_b4;
#[cfg(feature = "script")]
#[path = "bl_ops_b5.rs"]
mod bl_ops_b5;
#[cfg(feature = "script")]
#[path = "blend_text_scripts.rs"]
mod blend_text_scripts;
#[cfg(feature = "script")]
#[path = "blood_motion.rs"]
mod blood_motion;
#[cfg(all(unix, feature = "script"))]
#[path = "bundled_python.rs"]
mod bundled_python;
#[cfg(feature = "script")]
#[path = "camera_fit_solve.rs"]
mod camera_fit_solve;
#[cfg(feature = "script")]
#[path = "capability_inventory.rs"]
mod capability_inventory;
#[cfg(feature = "script")]
#[path = "clean_paths_and_nits.rs"]
mod clean_paths_and_nits;
#[cfg(feature = "script")]
#[path = "compact_results.rs"]
mod compact_results;
#[cfg(feature = "script")]
#[path = "compositor_hint.rs"]
mod compositor_hint;
#[path = "config_isolation.rs"]
mod config_isolation;
#[cfg(feature = "script")]
#[path = "contact_sheet_auto_gpu.rs"]
mod contact_sheet_auto_gpu;
#[cfg(feature = "script")]
#[path = "contact_sheet_images.rs"]
mod contact_sheet_images;
#[cfg(feature = "script")]
#[path = "contact_sheet_linked_cache.rs"]
mod contact_sheet_linked_cache;
#[cfg(feature = "script")]
#[path = "contact_sheet_markers_gpu.rs"]
mod contact_sheet_markers_gpu;
#[cfg(feature = "script")]
#[path = "contact_sheet_scene.rs"]
mod contact_sheet_scene;
#[cfg(feature = "script")]
#[path = "contact_sheet_shots.rs"]
mod contact_sheet_shots;
#[cfg(feature = "script")]
#[path = "contact_sheet_shots_gpu.rs"]
mod contact_sheet_shots_gpu;
#[cfg(feature = "script")]
#[path = "custom_props_inspect.rs"]
mod custom_props_inspect;
#[cfg(feature = "script")]
#[path = "cycles_blender_regression.rs"]
mod cycles_blender_regression;
#[cfg(feature = "script")]
#[path = "cycles_device_stock.rs"]
mod cycles_device_stock;
#[cfg(feature = "script")]
#[path = "cycles_native_parity.rs"]
mod cycles_native_parity;
#[cfg(feature = "script")]
#[path = "cycles_persistent_material.rs"]
mod cycles_persistent_material;
#[cfg(feature = "script")]
#[path = "cycles_persistent_settings.rs"]
mod cycles_persistent_settings;
#[cfg(feature = "script")]
#[path = "cycles_soak.rs"]
mod cycles_soak;
#[cfg(feature = "script")]
#[path = "digest_fields.rs"]
mod digest_fields;
#[cfg(feature = "script")]
#[path = "digest_inspect_fields.rs"]
mod digest_inspect_fields;
#[cfg(feature = "script")]
#[path = "digest_precision.rs"]
mod digest_precision;
#[cfg(feature = "script")]
#[path = "driver_repair.rs"]
mod driver_repair;
#[cfg(feature = "script")]
#[path = "encode_mp4_matches_stock.rs"]
mod encode_mp4_matches_stock;
#[cfg(feature = "script")]
#[path = "enum_flag_props_match_stock.rs"]
mod enum_flag_props_match_stock;
#[cfg(feature = "script")]
#[path = "eval3_misc.rs"]
mod eval3_misc;
#[path = "export_format.rs"]
mod export_format;
#[cfg(feature = "script")]
#[path = "extensions_e2e.rs"]
mod extensions_e2e;
#[cfg(feature = "script")]
#[path = "fbx.rs"]
mod fbx;
#[cfg(feature = "script")]
#[path = "file_rollback.rs"]
mod file_rollback;
#[cfg(feature = "script")]
#[path = "fluid_psychoscript_parity.rs"]
mod fluid_psychoscript_parity;
#[cfg(feature = "script")]
#[path = "fluid_tear_soak.rs"]
mod fluid_tear_soak;
#[cfg(all(unix, feature = "script"))]
#[path = "frame_write_refused.rs"]
mod frame_write_refused;
#[cfg(feature = "script")]
#[path = "freestyle_oracle_matrix.rs"]
mod freestyle_oracle_matrix;
#[cfg(feature = "script")]
#[path = "freestyle_psychoscript.rs"]
mod freestyle_psychoscript;
#[cfg(feature = "script")]
#[path = "freestyle_soak_and_perf.rs"]
mod freestyle_soak_and_perf;
#[cfg(feature = "script")]
#[path = "freestyle_stock_adoption.rs"]
mod freestyle_stock_adoption;
#[cfg(feature = "script")]
#[path = "gltf.rs"]
mod gltf;
#[cfg(feature = "script")]
#[path = "gltf_publish_rollback.rs"]
mod gltf_publish_rollback;
#[cfg(feature = "script")]
#[path = "gpu_backface_culling.rs"]
mod gpu_backface_culling;
#[cfg(feature = "script")]
#[path = "gpu_busy_rollback.rs"]
mod gpu_busy_rollback;
#[cfg(feature = "script")]
#[path = "gpu_cold_shaders.rs"]
mod gpu_cold_shaders;
#[cfg(feature = "script")]
#[path = "gpu_cycles_default_device.rs"]
mod gpu_cycles_default_device;
#[cfg(feature = "script")]
#[path = "gpu_cycles_device_stock.rs"]
mod gpu_cycles_device_stock;
#[cfg(feature = "script")]
#[path = "gpu_cycles_native_parity.rs"]
mod gpu_cycles_native_parity;
#[cfg(feature = "script")]
#[path = "gpu_freestyle_stock_adoption.rs"]
mod gpu_freestyle_stock_adoption;
#[cfg(feature = "script")]
#[path = "gpu_light_accumulation.rs"]
mod gpu_light_accumulation;
#[cfg(feature = "script")]
#[path = "gpu_persistent_correctness.rs"]
mod gpu_persistent_correctness;
#[cfg(feature = "script")]
#[path = "gpu_persistent_samples.rs"]
mod gpu_persistent_samples;
#[cfg(feature = "script")]
#[path = "gpu_render_matches_stock.rs"]
mod gpu_render_matches_stock;
#[cfg(feature = "script")]
#[path = "gpu_slot_hold.rs"]
mod gpu_slot_hold;
#[cfg(feature = "script")]
#[path = "handles_across_depsgraph_match_stock.rs"]
mod handles_across_depsgraph_match_stock;
#[cfg(feature = "script")]
#[path = "hidden_objects_eval.rs"]
mod hidden_objects_eval;
#[cfg(feature = "script")]
#[path = "image_save_matches_stock.rs"]
mod image_save_matches_stock;
#[cfg(feature = "script")]
#[path = "keyframe_clobber_warning.rs"]
mod keyframe_clobber_warning;
#[cfg(feature = "script")]
#[path = "lazy_eval.rs"]
mod lazy_eval;
#[path = "lib_patch_reported.rs"]
mod lib_patch_reported;
#[cfg(feature = "script")]
#[path = "library_paths.rs"]
mod library_paths;
#[cfg(feature = "script")]
#[path = "matrix_normalize_matches_stock.rs"]
mod matrix_normalize_matches_stock;
#[cfg(feature = "script")]
#[path = "mirror_fences.rs"]
mod mirror_fences;
#[cfg(feature = "script")]
#[path = "movie_files.rs"]
mod movie_files;
#[cfg(feature = "script")]
#[path = "movie_parallel_frames.rs"]
mod movie_parallel_frames;
#[cfg(feature = "script")]
#[path = "no_python.rs"]
mod no_python;
#[cfg(feature = "script")]
#[path = "no_python_foreign.rs"]
mod no_python_foreign;
#[cfg(feature = "script")]
#[path = "operator_reports.rs"]
mod operator_reports;
#[cfg(feature = "script")]
#[path = "override_reopen.rs"]
mod override_reopen;
#[cfg(feature = "script")]
#[path = "parking.rs"]
mod parking;
#[cfg(feature = "script")]
#[path = "parking_app.rs"]
mod parking_app;
#[cfg(feature = "script")]
#[path = "persistent_render_scene_ops.rs"]
mod persistent_render_scene_ops;
#[cfg(feature = "script")]
#[path = "pilot_bugs.rs"]
mod pilot_bugs;
#[cfg(feature = "script")]
#[path = "raw_image.rs"]
mod raw_image;
#[cfg(feature = "script")]
#[path = "recipe_producer.rs"]
mod recipe_producer;
#[cfg(feature = "script")]
#[path = "render_bake.rs"]
mod render_bake;
#[cfg(feature = "script")]
#[path = "render_colour_mode.rs"]
mod render_colour_mode;
#[path = "render_console_capture.rs"]
mod render_console_capture;
#[path = "render_degraded_warnings.rs"]
mod render_degraded_warnings;
#[cfg(feature = "script")]
#[path = "render_device_gpu.rs"]
mod render_device_gpu;
#[cfg(feature = "script")]
#[path = "render_flush.rs"]
mod render_flush;
#[cfg(feature = "script")]
#[path = "render_frame_reference.rs"]
mod render_frame_reference;
#[cfg(feature = "script")]
#[path = "render_frame_reporting.rs"]
mod render_frame_reporting;
#[cfg(feature = "script")]
#[path = "render_inputs.rs"]
mod render_inputs;
#[cfg(feature = "script")]
#[path = "render_keyed_settings_match_stock.rs"]
mod render_keyed_settings_match_stock;
#[cfg(feature = "script")]
#[path = "render_matches_stock.rs"]
mod render_matches_stock;
#[cfg(feature = "script")]
#[path = "render_mirror.rs"]
mod render_mirror;
#[cfg(feature = "script")]
#[path = "render_overrides.rs"]
mod render_overrides;
#[cfg(feature = "script")]
#[path = "render_overrides_gpu.rs"]
mod render_overrides_gpu;
#[cfg(feature = "script")]
#[path = "render_preview_path.rs"]
mod render_preview_path;
#[cfg(feature = "script")]
#[path = "render_previews.rs"]
mod render_previews;
#[cfg(feature = "script")]
#[path = "render_result_schemas.rs"]
mod render_result_schemas;
#[cfg(feature = "script")]
#[path = "render_wireframe_gpu.rs"]
mod render_wireframe_gpu;
#[cfg(feature = "script")]
#[path = "renderer_drift.rs"]
mod renderer_drift;
#[cfg(feature = "script")]
#[path = "rig_armature.rs"]
mod rig_armature;
#[cfg(feature = "script")]
#[path = "rigidbody_bake.rs"]
mod rigidbody_bake;
#[cfg(feature = "script")]
#[path = "rs06_scene_objects.rs"]
mod rs06_scene_objects;
#[cfg(feature = "script")]
#[path = "rs10_snapshots_diff.rs"]
mod rs10_snapshots_diff;
#[path = "rs11_render_fast.rs"]
mod rs11_render_fast;
#[cfg(feature = "script")]
#[path = "rs12_bake_assets.rs"]
mod rs12_bake_assets;
#[path = "rs13_oracle_python.rs"]
mod rs13_oracle_python;
#[cfg(feature = "script")]
#[path = "save_keeps_mirror.rs"]
mod save_keeps_mirror;
#[cfg(feature = "script")]
#[path = "save_keeps_unused_ids.rs"]
mod save_keeps_unused_ids;
#[cfg(feature = "script")]
#[path = "save_leaves_depsgraph_evaluated.rs"]
mod save_leaves_depsgraph_evaluated;
#[cfg(feature = "script")]
#[path = "save_matches_stock.rs"]
mod save_matches_stock;
#[cfg(feature = "script")]
#[path = "scene_overview.rs"]
mod scene_overview;
#[cfg(feature = "script")]
#[path = "scene_simplify_matches_stock.rs"]
mod scene_simplify_matches_stock;
#[cfg(feature = "script")]
#[path = "scene_validate_targets.rs"]
mod scene_validate_targets;
#[cfg(feature = "script")]
#[path = "scene_validate_zero_scale.rs"]
mod scene_validate_zero_scale;
#[cfg(feature = "script")]
#[path = "scene_watch.rs"]
mod scene_watch;
#[path = "scratch_owner.rs"]
mod scratch_owner;
#[cfg(feature = "script")]
#[path = "script_bpy_path.rs"]
mod script_bpy_path;
#[cfg(feature = "script")]
#[path = "script_call_overhead_bench.rs"]
mod script_call_overhead_bench;
#[cfg(feature = "script")]
#[path = "script_digest_in_memory.rs"]
mod script_digest_in_memory;
#[cfg(feature = "script")]
#[path = "script_fs.rs"]
mod script_fs;
#[cfg(all(feature = "script", target_os = "linux"))]
#[path = "script_limits_rss.rs"]
mod script_limits_rss;
#[cfg(feature = "script")]
#[path = "script_math.rs"]
mod script_math;
#[cfg(feature = "script")]
#[path = "script_modules.rs"]
mod script_modules;
#[cfg(feature = "script")]
#[path = "script_post_files.rs"]
mod script_post_files;
#[cfg(feature = "script")]
#[path = "script_result_inline_or_file.rs"]
mod script_result_inline_or_file;
#[cfg(feature = "script")]
#[path = "script_rna.rs"]
mod script_rna;
#[cfg(feature = "script")]
#[path = "script_rollback_edit_modes.rs"]
mod script_rollback_edit_modes;
#[cfg(feature = "script")]
#[path = "script_rollback_exact.rs"]
mod script_rollback_exact;
#[cfg(feature = "script")]
#[path = "script_rollback_paths.rs"]
mod script_rollback_paths;
#[cfg(feature = "script")]
#[path = "script_rollback_pixels.rs"]
mod script_rollback_pixels;
#[cfg(feature = "script")]
#[path = "script_rollback_success.rs"]
mod script_rollback_success;
#[cfg(feature = "script")]
#[path = "script_rollback_unused_linked.rs"]
mod script_rollback_unused_linked;
#[cfg(feature = "script")]
#[path = "script_run.rs"]
mod script_run;
#[cfg(not(feature = "script"))]
#[path = "script_run_stub.rs"]
mod script_run_stub;
#[cfg(feature = "script")]
#[path = "script_scene_write.rs"]
mod script_scene_write;
#[cfg(feature = "script")]
#[path = "script_steps.rs"]
mod script_steps;
#[cfg(feature = "script")]
#[path = "sequence_audio.rs"]
mod sequence_audio;
#[path = "sequence_influence.rs"]
mod sequence_influence;
#[cfg(feature = "script")]
#[path = "session_digest.rs"]
mod session_digest;
#[cfg(feature = "script")]
#[path = "shot_digest.rs"]
mod shot_digest;
#[path = "skeleton_in_process.rs"]
mod skeleton_in_process;
#[cfg(feature = "script")]
#[path = "snapshot_diff_renames.rs"]
mod snapshot_diff_renames;
#[cfg(feature = "script")]
#[path = "snapshot_tree.rs"]
mod snapshot_tree;
#[cfg(feature = "script")]
#[path = "spatial_frames.rs"]
mod spatial_frames;
#[cfg(feature = "script")]
#[path = "spatial_hierarchy.rs"]
mod spatial_hierarchy;
#[cfg(feature = "script")]
#[path = "spatial_occlusion.rs"]
mod spatial_occlusion;
#[cfg(feature = "script")]
#[path = "spatial_queries.rs"]
mod spatial_queries;
#[path = "spec_contract.rs"]
mod spec_contract;
#[path = "spec_examples_dispatch.rs"]
mod spec_examples_dispatch;
#[path = "spec_params_read.rs"]
mod spec_params_read;
#[cfg(feature = "script")]
#[path = "spec_result_schema.rs"]
mod spec_result_schema;
#[cfg(feature = "script")]
#[path = "spec_result_schema_effects.rs"]
mod spec_result_schema_effects;
#[path = "step1_compact_inspect.rs"]
mod step1_compact_inspect;
#[cfg(feature = "script")]
#[path = "step1_rna_and_schema.rs"]
mod step1_rna_and_schema;
#[cfg(feature = "script")]
#[path = "step1_script_files_digest.rs"]
mod step1_script_files_digest;
#[cfg(feature = "script")]
#[path = "step1_session_file.rs"]
mod step1_session_file;
#[cfg(all(feature = "script", feature = "farm"))]
#[path = "still_seal.rs"]
mod still_seal;
#[cfg(feature = "script")]
#[path = "text_references.rs"]
mod text_references;
#[path = "tilde_expansion.rs"]
mod tilde_expansion;
#[path = "verified_sequence.rs"]
mod verified_sequence;
#[cfg(feature = "script")]
#[path = "web_export_budgets.rs"]
mod web_export_budgets;

#[test]
fn all_test_files_are_registered_in_integration_rs() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let tests_dir = manifest_dir.join("tests");
    let integration_src = std::fs::read_to_string(tests_dir.join("integration.rs"))
        .expect("read tests/integration.rs");
    let mut unregistered = Vec::new();
    for entry in std::fs::read_dir(&tests_dir).expect("read tests/") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == "integration.rs" {
            continue;
        }
        let needle = format!("#[path = \"{name}\"]");
        if !integration_src.contains(&needle) {
            unregistered.push(name.to_string());
        }
    }
    unregistered.sort();
    assert!(
        unregistered.is_empty(),
        "Unregistered integration test file(s) in crates/ba-commands/tests/: {:?}. \
         autotests = false is enabled to keep a single test binary (~130 MiB instead of ~19 GiB); \
         register each new file in crates/ba-commands/tests/integration.rs via `#[path = \"<file>.rs\"] mod <name>;` \
         (and guard standalone BlenderEngine::init* tests with `if !crate::support::in_fresh_process() {{ return; }}`).",
        unregistered
    );
}
