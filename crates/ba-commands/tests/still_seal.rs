//! A renderer process's farm still reuses its exact copy only when `render_lane` armed a permit
//! for the same frame scene, and only across a proven empty patch from the same prior revision.
//! Every other state (no permit, new revision, new exact scene, failure, changed config, scratch,
//! trust or live scene) takes a fresh copy. These tests drive the same arm/disarm calls the
//! renderer makes; there is no executor and no render.

use ba_commands::render_export::{Arming, Permit, seal_still};
use ba_commands::{CommandContext, HandlerRegistry, SessionState};
use ba_protocol::BaConfig;
use ba_spec::SpecRegistry;
use blender_sys::{BlenderEngine, shared_engine};
use serde_json::{Value, json};
use std::sync::Arc;

struct Session<'a> {
    eng: &'a BlenderEngine,
    handlers: HandlerRegistry,
    specs: SpecRegistry,
    state: SessionState,
    cfg: BaConfig,
}

impl<'a> Session<'a> {
    fn new(eng: &'a BlenderEngine, name: &str) -> Self {
        let mut s = Self {
            eng,
            handlers: HandlerRegistry::new(),
            specs: SpecRegistry::load_all(),
            state: SessionState::new(name),
            cfg: BaConfig::default(),
        };
        s.ok("session.reset", json!({}));
        s.eng.rna_set_str("scene.render.engine", "CYCLES").unwrap();
        s.state.freestyle_scripts_trusted = false;
        s
    }
    fn ok(&mut self, cmd: &str, params: Value) -> Value {
        self.handlers
            .dispatch(
                cmd,
                &params,
                self.eng,
                &mut self.state,
                &mut self.cfg,
                &self.specs,
            )
            .unwrap_or_else(|e| panic!("{cmd} failed: {e:?}"))
    }
    /// What `render_lane` does before dispatching a frame.
    fn arm(&mut self, revision: u64, unchanged: bool) {
        let permit = Permit::new(revision, &self.cfg, &self.state.scratch_dir).unwrap();
        self.state
            .still_seal
            .get_mut()
            .unwrap()
            .arm(permit, unchanged);
    }
    fn disarm(&mut self) {
        self.state.still_seal.get_mut().unwrap().disarm();
    }
    fn seal(&mut self) -> Arc<memmap2::Mmap> {
        let ctx = CommandContext {
            engine: self.eng,
            state: &mut self.state,
            config: &mut self.cfg,
            registry: &self.specs,
            registered_commands: &[],
        };
        seal_still(&ctx).expect("exact seal")
    }
}

#[test]
fn disabled_by_default_and_after_failure() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "still-seal-off");
        let (a, b) = (s.seal(), s.seal());
        assert!(
            !Arc::ptr_eq(&a, &b),
            "no permit: author/CPU path never reuses"
        );
        assert_eq!(&a[..], &b[..]);

        s.arm(1, false);
        let (a, b) = (s.seal(), s.seal());
        assert!(Arc::ptr_eq(&a, &b), "armed: reuse");
        s.disarm(); // error, RenderState mismatch, nonframe or pressure
        let c = s.seal();
        assert!(!Arc::ptr_eq(&a, &c), "disarm drops the copy");
        assert!(!Arc::ptr_eq(&c, &s.seal()), "and disables reuse");
    });
}

#[test]
fn only_a_proven_empty_patch_at_the_same_revision_keeps_the_copy() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "still-seal-patch");
        s.arm(7, false);
        let first = s.seal();

        // Next task: empty patch from prior revision 7 to 7.
        s.arm(7, true);
        assert!(
            Arc::ptr_eq(&first, &s.seal()),
            "empty unchanged patch reuses"
        );

        // Same revision but not proven by a patch (a new exact load of the same number).
        s.arm(7, false);
        let exact = s.seal();
        assert!(!Arc::ptr_eq(&first, &exact), "a new exact scene is stale");

        // A patch that moved the revision.
        s.arm(8, true);
        let moved = s.seal();
        assert!(!Arc::ptr_eq(&exact, &moved), "new revision is stale");
        assert!(Arc::ptr_eq(&moved, &s.seal()));

        // A non-empty patch lands as `unchanged == false` at the same revision number.
        s.arm(8, false);
        assert!(!Arc::ptr_eq(&moved, &s.seal()), "non-empty delta is stale");
    });
}

#[test]
fn config_scratch_trust_and_live_scene_must_still_match() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "still-seal-key");
        s.arm(1, false);
        let a = s.seal();
        assert!(Arc::ptr_eq(&a, &s.seal()));

        // Config changed after arming: permit no longer matches, plain seal, nothing cached.
        s.cfg.cycles_device = "CUDA".into();
        let b = s.seal();
        assert!(!Arc::ptr_eq(&a, &b) && !Arc::ptr_eq(&b, &s.seal()));
        s.arm(1, true);
        assert!(
            !Arc::ptr_eq(&a, &s.seal()),
            "changed config drops the copy on re-arm"
        );

        // Trusted Freestyle scripts never reuse.
        s.state.freestyle_scripts_trusted = true;
        let t = s.seal();
        assert!(!Arc::ptr_eq(&t, &s.seal()));
        s.state.freestyle_scripts_trusted = false;

        // A live RenderState change under an unchanged permit fails the fingerprint.
        s.arm(2, false);
        let c = s.seal();
        assert!(Arc::ptr_eq(&c, &s.seal()));
        eng.rna_set_i32("scene.render.resolution_x", 321).unwrap();
        let d = s.seal();
        assert!(!Arc::ptr_eq(&c, &d), "fingerprint mismatch reseals");
        assert!(Arc::ptr_eq(&d, &s.seal()));
    });
}

/// The renderer's own decision (`StillSeal::arm_task`), driven with what `render_lane` knows.
#[test]
fn arming_decision_matches_the_renderer_rules() {
    shared_engine(|eng| {
        let mut s = Session::new(eng, "still-seal-arming");
        s.cfg.cycles_device = "OPTIX".into();
        let scratch = s.state.scratch_dir.clone();
        let cfg = s.cfg.clone();
        let task = |frame, trusted, same_scratch, prior, revision, changes| Arming {
            frame,
            trusted,
            config: &cfg,
            scratch: &scratch,
            same_scratch,
            prior,
            revision,
            changes,
        };
        let arm = |s: &mut Session<'_>, a: Arming<'_>| {
            let armed = s.state.still_seal.get_mut().unwrap().arm_task(&a);
            (armed, s.seal())
        };

        // New exact scene (no change count) arms but is a new copy.
        let (armed, first) = arm(&mut s, task(true, false, true, None, 5, None));
        assert!(armed && Arc::ptr_eq(&first, &s.seal()));
        // Proven empty patch 5 -> 5 keeps the copy.
        let (_, kept) = arm(&mut s, task(true, false, true, Some(5), 5, Some(0)));
        assert!(Arc::ptr_eq(&first, &kept));
        // Non-empty patch, new revision, an exact reload, other scratch each drop it.
        for (same, prior, rev, changes) in [
            (true, Some(5), 5, Some(1)),
            (true, Some(5), 6, Some(0)),
            (true, Some(5), 5, None),
            (false, Some(5), 5, Some(0)),
        ] {
            let (_, base) = arm(&mut s, task(true, false, true, Some(5), 5, Some(0)));
            let (_, next) = arm(&mut s, task(true, false, same, prior, rev, changes));
            assert!(
                !Arc::ptr_eq(&base, &next),
                "{same} {prior:?} {rev} {changes:?}"
            );
        }
        // Nonframe or trusted scripts leave it disabled and drop the copy.
        for (frame, trusted) in [(false, false), (true, true)] {
            let (_, base) = arm(&mut s, task(true, false, true, Some(5), 5, Some(0)));
            let (armed, next) = arm(&mut s, task(frame, trusted, true, Some(5), 5, Some(0)));
            assert!(!armed && !Arc::ptr_eq(&base, &next));
            assert!(!Arc::ptr_eq(&next, &s.seal()), "disabled never reuses");
        }
    });
}
