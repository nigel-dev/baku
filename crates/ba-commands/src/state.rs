use ba_protocol::platform::scratch_dir;
use ba_supervisor::liveness::{OwnedDir, remove_unowned_dir};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Format tag of the snapshot manifest [`SessionState::save_snapshots`] returns and
/// [`SessionState::load_snapshots`] accepts.
pub const SNAPSHOTS_FORMAT: &str = "baku.snapshots/1";
/// Subdirectory of a checkpoint dir that holds snapshot blobs, kept apart from the live scene copy
/// (`scene.blend`) so a snapshot named "scene" can never be overwritten by a park.
pub const SNAPSHOTS_DIR: &str = "snapshots";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub name: String,
    pub path: PathBuf,
    pub parent: Option<String>,
    pub note: String,
    pub created_at: f64,
    pub bytes: u64,
    pub objects: usize,
    /// Whether the scene's Freestyle style scripts were trusted when the snapshot was taken: the
    /// file's own styles run only when the session opted in, and a restore puts the bit back
    /// with the scene instead of inheriting the process's current one. A snapshot from an older
    /// manifest that does not record it restores it as untrusted.
    #[serde(default)]
    pub freestyle_scripts_trusted: bool,
    /// Hash of every datablock in the snapshot's uncompressed .blend, keyed by ID code and
    /// name (crate::blend_digest::digest_blend_ids).
    pub id_digest: BTreeMap<(String, String), u64>,
    /// The file journal's next sequence number when the snapshot was saved: its restore point for
    /// the files Baku wrote (crate::file_rollback).
    pub file_seq: u64,
}

pub struct SessionState {
    pub inputs: crate::render_inputs::Inputs,
    pub mirror: crate::mirror::Mirror,
    pub session_id: String,
    pub started_at: Instant,
    pub scratch_dir: PathBuf,
    /// Staged post renders share a single review slot despite their fresh
    /// output names. Ordinary renders keep their own per-output slots.
    #[cfg(feature = "script")]
    pub(crate) post_preview: Option<PathBuf>,
    /// This process's ownership of `scratch_dir`; None when the dir could not be made (the commands
    /// that write there report it).
    scratch_owner: Option<OwnedDir>,
    /// Changes on a scene write or restart. A producer that observed an intervening
    /// revision may not publish even if the final scene digest matches again.
    pub(crate) producer_generation: u64,
    /// Counts scripts that touched the live scene, including rolled-back
    /// writes. A read-only inspector can preserve the watch snapshot.
    pub script_touch_epoch: u64,
    pub command_count: u64,
    pub dirty: bool,
    /// Whether the Freestyle style scripts this scene carries may run. It belongs to the scene,
    /// not the process: a fresh session's scene is the caller's own (trusted, as caller work is),
    /// while a file's styles are trusted only when the session opted in (session.open
    /// run_scripts), and a plain open, a snapshot restore or a parked session that did not opt in
    /// must never inherit trust.
    pub freestyle_scripts_trusted: bool,
    pub shutdown_requested: bool,
    pub snapshots: BTreeMap<String, SnapshotMeta>,
    pub snapshot_order: Vec<String>,
    pub current_snapshot: Option<String>,
    pub snapshot_seq: u64,
    pub oracle_cache: Option<serde_json::Value>,
    /// Per-shot contact-sheet tiles (render.contact_sheet shots=true).
    pub shot_tiles: crate::shots::TileCache,
    /// Depsgraph evaluation left for the next command that needs it (see `eval`).
    pub eval_pending: Option<crate::eval::Pending>,
    /// The files Baku wrote since the oldest restore point, and what they held before
    /// (crate::file_rollback).
    pub files: crate::file_rollback::FileJournal,
    /// The running atomic script.run's restore point for files.
    pub file_run: Option<u64>,
    /// Optional bound project directory for verified Baku extensions (from BAKU_EXTENSIONS_PROJECT).
    pub extensions_project: Option<PathBuf>,
    /// The renderer-armed exact-copy cache for farm stills; disabled until a GPU renderer's
    /// render_lane arms it (crate::render_export::seal_still).
    #[cfg(feature = "farm")]
    pub still_seal: crate::render_export::StillCache,
}

/// This process's own dir for `session_id` in `scratch`: `<scratch>/<session>-<pid>`. It holds
/// the session's snapshots and auto-named renders, and Blender's session temp dir (ba-daemon points
/// TMPDIR here). The process owns it as an [`OwnedDir`]: removed at a clean exit; a killed
/// process's is removed by the next sweep of the session's scratch, never a live owner's.
pub fn session_dir(scratch: &std::path::Path, session_id: &str) -> PathBuf {
    scratch.join(format!("{}-{}", session_id, std::process::id()))
}

impl SessionState {
    /// Compare before and after a dispatch to invalidate playback on ordinary scene writes too.
    pub fn producer_generation(&self) -> u64 {
        self.producer_generation
    }

    /// A session whose snapshot dir is [`session_dir`] in this process's scratch folder
    /// (`ba_protocol::platform::scratch_dir`).
    pub fn new(session_id: impl Into<String>) -> Self {
        let session_id = session_id.into();
        let dir = session_dir(&scratch_dir(), &session_id);
        let owner = OwnedDir::create(&dir).ok();
        Self::with_dir(session_id, dir, owner)
    }

    /// A session whose snapshot dir is `dir`, which this process already owns.
    pub fn in_dir(session_id: impl Into<String>, dir: OwnedDir) -> Self {
        Self::with_dir(session_id.into(), dir.path().to_path_buf(), Some(dir))
    }

    fn with_dir(session_id: String, scratch_dir: PathBuf, scratch_owner: Option<OwnedDir>) -> Self {
        Self {
            session_id,
            started_at: Instant::now(),
            scratch_dir,
            #[cfg(feature = "script")]
            post_preview: None,
            scratch_owner,
            producer_generation: std::hash::BuildHasher::hash_one(
                &std::hash::RandomState::new(),
                std::time::SystemTime::now(),
            ),
            script_touch_epoch: 0,
            command_count: 0,
            inputs: Default::default(),
            mirror: Default::default(),
            dirty: false,
            // A new session's empty scene is the caller's own, authored through D and C: its
            // styles are caller work, trusted like any other. Only opening a file can change this.
            freestyle_scripts_trusted: true,
            shutdown_requested: false,
            snapshots: BTreeMap::new(),
            snapshot_order: Vec::new(),
            current_snapshot: None,
            snapshot_seq: 0,
            oracle_cache: None,
            shot_tiles: Default::default(),
            eval_pending: None,
            files: Default::default(),
            file_run: None,
            extensions_project: None,
            #[cfg(feature = "farm")]
            still_seal: Default::default(),
        }
    }

    /// The directory of the kept file states.
    pub fn file_store(&self) -> PathBuf {
        self.scratch_dir.join(crate::file_rollback::STORE_DIR)
    }

    /// The latest restore point for files (a snapshot or the running atomic script.run).
    pub fn latest_file_point(&self) -> Option<u64> {
        self.snapshots
            .values()
            .map(|s| s.file_seq)
            .chain(self.file_run)
            .max()
    }

    /// Before Baku writes `path`: keep what the file holds when a restore point needs it (see
    /// crate::file_rollback). Err (nothing touched) when the running atomic run needs it and it
    /// cannot be kept. Ok(Some(key)): call [`Self::after_file_write`] with the key once the write
    /// is done or failed. Without a restore point nothing is looked at.
    pub fn before_file_write(
        &mut self,
        path: &Path,
        cap: u64,
    ) -> Result<Option<PathBuf>, ba_protocol::CommandError> {
        let Some(point) = self.latest_file_point() else {
            return Ok(None);
        };
        let refuse = self.file_run.is_some();
        let key = match crate::file_rollback::file_key(path) {
            Ok(key) => key,
            Err(reason) if refuse => {
                return Err(ba_protocol::CommandError::new(
                    ba_protocol::ErrorCode::InvalidState,
                    format!("Did not write '{}': {reason}", path.display()),
                )
                .with_hint("Write to a path that resolves, or pass script.run atomic: false."));
            }
            Err(_) => return Ok(None),
        };
        let store = self.file_store();
        let key = self.files.before_write(&store, &key, point, refuse, cap)?;
        Ok(Some(key))
    }

    pub fn after_file_write(&mut self, key: &Path) {
        self.files.after_write(key);
    }

    /// Decide how to put the files Baku wrote since `point` back (keeping what they hold now);
    /// [`Self::apply_files`] writes it. `remove_new`: remove files made since the point (a failed
    /// atomic run) rather than keep them (snapshot.restore). `refuse`: fail if a state cannot be
    /// kept, before anything is touched.
    pub fn plan_files(
        &mut self,
        point: u64,
        cap: u64,
        remove_new: bool,
        refuse: bool,
    ) -> Result<crate::file_rollback::Plan, ba_protocol::CommandError> {
        if !self.files.touched_since(point) && !self.files.has_stuck() {
            return Ok(Default::default());
        }
        let store = self.file_store();
        let latest = self.latest_file_point().unwrap_or(point).max(point);
        self.files
            .plan(&store, point, latest, remove_new, refuse, cap)
    }

    pub fn apply_files(
        &mut self,
        plan: crate::file_rollback::Plan,
    ) -> crate::file_rollback::Restored {
        let store = self.file_store();
        self.files.apply(&store, plan)
    }
    /// Drop the kept file states no snapshot or running atomic run can need.
    pub fn forget_files(&mut self) {
        if self.files.is_empty() {
            return;
        }
        let store = self.file_store();
        let oldest = self
            .snapshots
            .values()
            .map(|s| s.file_seq)
            .chain(self.file_run)
            .min();
        self.files.forget_before(&store, oldest);
    }

    /// Copy every snapshot blob into `dir/snapshots` and return the manifest the caller stores in
    /// its checkpoint metadata ([`Self::load_snapshots`] takes that value back). The blobs stay in
    /// their own subdirectory, never beside the live scene copy `scene.blend`.
    ///
    /// Blobs are byte copies, never moves: the scratch files stay in place until this session
    /// drops, so a failed park loses nothing. A snapshot whose blob is missing or is not a regular
    /// file is not reported as stored: its row has `file: null` and `pinned` lists the absolute
    /// path that must stay alive. A destination write error removes the copies made so far and
    /// fails, so the caller reopens admission instead of parking an incomplete checkpoint.
    pub fn save_snapshots(&self, dir: &Path) -> Result<Value, String> {
        let blobs = dir.join(SNAPSHOTS_DIR);
        let mut written = Vec::new();
        let saved = (|| {
            if !self.snapshots.is_empty() {
                std::fs::create_dir_all(&blobs)
                    .map_err(|e| format!("create snapshot dir {}: {e}", blobs.display()))?;
            }
            let manifest = self.store_snapshots(&blobs, &mut written)?;
            if !self.snapshots.is_empty() {
                // The checkpoint's own flush covers the subdirectory entry, not the blobs in it.
                ba_supervisor::durable::sync_dir(&blobs)
                    .map_err(|e| format!("flush snapshot dir {}: {e}", blobs.display()))?;
            }
            Ok(manifest)
        })();
        match saved {
            Ok(manifest) => Ok(manifest),
            Err(error) => {
                for path in &written {
                    let _ = std::fs::remove_file(path);
                }
                Err(error)
            }
        }
    }

    fn store_snapshots(&self, blobs: &Path, written: &mut Vec<PathBuf>) -> Result<Value, String> {
        let mut rows = Vec::new();
        let mut pinned = Vec::new();
        for name in self.snapshot_names() {
            let Some(snapshot) = self.snapshots.get(&name) else {
                continue;
            };
            let (file, reason) = match store_snapshot_blob(&snapshot.path, blobs)? {
                Stored::Copied { file, path } => {
                    written.push(path);
                    (Some(file), None)
                }
                Stored::Pinned { reason } => (None, Some(reason)),
            };
            if let Some(reason) = &reason {
                pinned.push(json!({
                    "name": name,
                    "path": snapshot.path.to_string_lossy(),
                    "reason": reason,
                }));
            }
            rows.push(json!({
                "name": snapshot.name,
                "file": file,
                "reason": reason,
                "parent": snapshot.parent,
                "note": snapshot.note,
                "created_at": snapshot.created_at,
                "bytes": snapshot.bytes,
                "objects": snapshot.objects,
                "freestyle_scripts_trusted": snapshot.freestyle_scripts_trusted,
                "digest": digest_rows(&snapshot.id_digest),
                "file_seq": snapshot.file_seq,
            }));
        }
        // The kept file states the snapshots can still restore, beside their blobs.
        let blobs_dir = blobs.with_file_name(crate::file_rollback::STORE_DIR);
        for hash in self.files.blobs() {
            std::fs::create_dir_all(&blobs_dir)
                .map_err(|e| format!("create {}: {e}", blobs_dir.display()))?;
            let to = blobs_dir.join(&hash);
            std::fs::copy(self.file_store().join(&hash), &to)
                .map_err(|e| format!("copy kept file state {hash}: {e}"))?;
            written.push(to);
        }
        Ok(json!({
            "format": SNAPSHOTS_FORMAT,
            "session": self.session_id,
            "order": self.snapshot_names(),
            "current": self.current_snapshot,
            "seq": self.snapshot_seq,
            "snapshots": rows,
            "pinned": pinned,
            "files": serde_json::to_value(&self.files).map_err(|e| e.to_string())?,
        }))
    }

    /// Restore the snapshots described by `meta` (a [`Self::save_snapshots`] manifest) from the
    /// `snapshots` subdirectory of `dir` into this session's scratch dir. Blobs are copied byte for
    /// byte, never linked to the old session; a name already used by a file in the new scratch dir
    /// gets a numeric suffix, so user-visible outputs are never overwritten.
    ///
    /// Every source blob is checked and staged before any state changes. On error nothing in
    /// `self` is modified; a session that already has snapshots refuses the load.
    pub fn load_snapshots(&mut self, dir: &Path, meta: &Value) -> Result<(), String> {
        let format = meta
            .get("format")
            .and_then(Value::as_str)
            .ok_or_else(|| "snapshot manifest has no format".to_string())?;
        if meta["session"] != self.session_id {
            return Err("snapshot manifest belongs to a different session".into());
        }
        if format != SNAPSHOTS_FORMAT {
            return Err(format!("unsupported snapshot manifest format '{format}'"));
        }
        if !self.snapshots.is_empty() {
            return Err(format!(
                "session '{}' already has {} snapshots; restore needs a fresh scratch dir",
                self.session_id,
                self.snapshots.len()
            ));
        }
        let rows = meta
            .get("snapshots")
            .and_then(Value::as_array)
            .ok_or_else(|| "snapshot manifest has no snapshots array".to_string())?;
        let blobs = dir.join(SNAPSHOTS_DIR);

        let mut loaded = Vec::with_capacity(rows.len());
        for row in rows {
            let name = row
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "snapshot row has no name".to_string())?
                .to_string();
            if loaded
                .iter()
                .any(|(snapshot, _): &(SnapshotMeta, PathBuf)| snapshot.name == name)
            {
                return Err(format!("snapshot manifest repeats snapshot '{name}'"));
            }
            let Some(file) = row.get("file").and_then(Value::as_str) else {
                let reason = row
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("not stored");
                return Err(format!(
                    "snapshot '{name}' was pinned, not copied ({reason}); it cannot be restored"
                ));
            };
            let source = resolve_blob(&blobs, file)?;
            let source_meta = std::fs::symlink_metadata(&source)
                .map_err(|e| format!("snapshot '{name}' blob {}: {e}", source.display()))?;
            if !source_meta.is_file() {
                return Err(format!(
                    "snapshot '{name}' blob {} is not a regular file",
                    source.display()
                ));
            }
            let snapshot = SnapshotMeta {
                name: name.clone(),
                path: PathBuf::new(),
                parent: row
                    .get("parent")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                note: row
                    .get("note")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                created_at: row
                    .get("created_at")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| format!("snapshot '{name}' has no created_at"))?,
                bytes: row.get("bytes").and_then(Value::as_u64).unwrap_or(0),
                objects: row.get("objects").and_then(Value::as_u64).unwrap_or(0) as usize,
                // Conservative for an older manifest: a snapshot that does not record the bit
                // restores its styles as untrusted.
                freestyle_scripts_trusted: row
                    .get("freestyle_scripts_trusted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                id_digest: digest_from_rows(&name, row.get("digest"))?,
                // A park from a build without file rollback: the journal starts empty, at 0.
                file_seq: row.get("file_seq").and_then(Value::as_u64).unwrap_or(0),
            };
            loaded.push((snapshot, source));
        }

        let stage = self.scratch_dir.join(format!(
            ".snapshot-restore-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&stage)
            .map_err(|e| format!("create staging dir {}: {e}", stage.display()))?;

        let mut moved = Vec::new();
        let staged = (|| -> Result<Vec<PathBuf>, String> {
            let mut paths = Vec::with_capacity(loaded.len());
            for (index, (snapshot, source)) in loaded.iter().enumerate() {
                let staged_path = stage.join(format!("{index}.blend"));
                std::fs::copy(source, &staged_path).map_err(|e| {
                    format!(
                        "copy snapshot '{}' from {}: {e}",
                        snapshot.name,
                        source.display()
                    )
                })?;
                let (destination, _) = unique_path(&self.scratch_dir, &stored_file_name(source))?;
                ba_protocol::platform::replace_file(&staged_path, &destination).map_err(|e| {
                    format!(
                        "move snapshot '{}' to {}: {e}",
                        snapshot.name,
                        destination.display()
                    )
                })?;
                moved.push(destination.clone());
                paths.push(destination);
            }
            Ok(paths)
        })();

        let paths = match staged {
            Ok(paths) => paths,
            Err(error) => {
                for path in &moved {
                    let _ = std::fs::remove_file(path);
                }
                let _ = std::fs::remove_dir_all(&stage);
                return Err(error);
            }
        };
        let _ = std::fs::remove_dir_all(&stage);

        // The kept file states, into this process's store.
        let files: crate::file_rollback::FileJournal = match meta.get("files") {
            Some(files) => serde_json::from_value(files.clone())
                .map_err(|e| format!("snapshot manifest files: {e}"))?,
            None => Default::default(),
        };
        let from = blobs.with_file_name(crate::file_rollback::STORE_DIR);
        let store = self.file_store();
        let mut copied = Vec::new();
        let carried = files.blobs().into_iter().try_for_each(|hash| {
            std::fs::create_dir_all(&store)
                .map_err(|e| format!("create {}: {e}", store.display()))?;
            std::fs::copy(from.join(&hash), store.join(&hash))
                .map_err(|e| format!("copy kept file state {hash}: {e}"))?;
            copied.push(store.join(&hash));
            Ok::<(), String>(())
        });
        if let Err(error) = carried {
            for path in copied.iter().chain(&paths) {
                let _ = std::fs::remove_file(path);
            }
            return Err(error);
        }
        self.files = files;

        let mut snapshots = BTreeMap::new();
        for ((snapshot, _), path) in loaded.into_iter().zip(paths) {
            snapshots.insert(snapshot.name.clone(), SnapshotMeta { path, ..snapshot });
        }
        let order: Vec<String> = meta
            .get("order")
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|name| snapshots.contains_key(*name))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut snapshot_order = Vec::with_capacity(snapshots.len());
        for name in order {
            if !snapshot_order.contains(&name) {
                snapshot_order.push(name);
            }
        }
        for name in snapshots.keys() {
            if !snapshot_order.contains(name) {
                snapshot_order.push(name.clone());
            }
        }
        let mut seq = meta.get("seq").and_then(Value::as_u64).unwrap_or(0);
        for name in snapshots.keys() {
            if let Some(suffix) = name.strip_prefix("snap-")
                && let Ok(number) = suffix.parse::<u64>()
            {
                seq = seq.max(number);
            }
        }
        self.current_snapshot = meta
            .get("current")
            .and_then(Value::as_str)
            .filter(|name| snapshots.contains_key(*name))
            .map(str::to_string);
        self.snapshot_seq = seq;
        self.snapshot_order = snapshot_order;
        self.snapshots = snapshots;
        Ok(())
    }

    /// Every snapshot name in creation order, then any name only present in the map.
    fn snapshot_names(&self) -> Vec<String> {
        let mut names = Vec::with_capacity(self.snapshots.len());
        for name in &self.snapshot_order {
            if self.snapshots.contains_key(name) && !names.contains(name) {
                names.push(name.clone());
            }
        }
        for name in self.snapshots.keys() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    }

    pub fn clear_snapshots(&mut self) {
        for meta in self.snapshots.values() {
            let _ = std::fs::remove_file(&meta.path);
        }
        self.snapshots.clear();
        self.snapshot_order.clear();
        self.current_snapshot = None;
        self.snapshot_seq = 0;
        self.forget_files();
    }
}

impl Drop for SessionState {
    fn drop(&mut self) {
        self.files.end_session();
        // The session ends with this process: the snapshot dirs its crashed predecessors
        // left for recovery go too, then its own (dropping its owner).
        remove_other_session_dirs(&self.session_id, &self.scratch_dir);
        self.scratch_owner.take();
    }
}

/// What happened to one snapshot blob while saving.
enum Stored {
    Copied { file: String, path: PathBuf },
    Pinned { reason: String },
}

/// Copy one snapshot blob into `dir` under a free name. Pinned means the source is gone or not a
/// regular file: the caller keeps its path in the manifest instead of claiming a copy.
fn store_snapshot_blob(source: &Path, dir: &Path) -> Result<Stored, String> {
    match std::fs::symlink_metadata(source) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Ok(Stored::Pinned {
                reason: "not a regular file".to_string(),
            });
        }
        Err(error) => {
            return Ok(Stored::Pinned {
                reason: format!("missing: {error}"),
            });
        }
    }
    // Open before copying so a later error is the destination's, not a vanished source.
    std::fs::File::open(source).map_err(|e| format!("read snapshot {}: {e}", source.display()))?;
    let (destination, file) = unique_path(dir, &stored_file_name(source))?;
    std::fs::copy(source, &destination).map_err(|e| {
        format!(
            "copy snapshot {} to {}: {e}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(Stored::Copied {
        file,
        path: destination,
    })
}

fn stored_file_name(source: &Path) -> String {
    match source.file_name().and_then(|name| name.to_str()) {
        Some(name) if !name.is_empty() && name != "." && name != ".." => name.to_string(),
        _ => "snapshot.blend".to_string(),
    }
}

/// `dir/base`, or `dir/<stem>-<n><ext>` when that exists. Never returns an existing path.
fn unique_path(dir: &Path, base: &str) -> Result<(PathBuf, String), String> {
    let base_path = Path::new(base);
    let stem = base_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("snapshot");
    let extension = base_path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{extension}"))
        .unwrap_or_default();
    for number in 1..=10_000u32 {
        let name = if number == 1 {
            base.to_string()
        } else {
            format!("{stem}-{number}{extension}")
        };
        let candidate = dir.join(&name);
        if !candidate.exists() {
            return Ok((candidate, name));
        }
    }
    Err(format!(
        "no free snapshot file name for '{base}' in {}",
        dir.display()
    ))
}

/// Whether `name` is one plain file name: no directory part, and on Windows no drive, no NTFS
/// stream ('name:stream') and no device name (`NUL`, `COM1`), which open something else.
pub(crate) fn plain_file_name(name: &str) -> bool {
    #[cfg(windows)]
    {
        if name.contains(':') || name.ends_with([' ', '.']) {
            return false;
        }
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        let numbered = stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9');
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered {
            return false;
        }
    }
    let path = Path::new(name);
    path.file_name() == Some(path.as_os_str())
}

fn resolve_blob(dir: &Path, file: &str) -> Result<PathBuf, String> {
    if !plain_file_name(file) {
        return Err(format!(
            "snapshot manifest file '{file}' is not a plain relative path"
        ));
    }
    Ok(dir.join(file))
}

fn digest_rows(digest: &BTreeMap<(String, String), u64>) -> Vec<Value> {
    digest
        .iter()
        .map(|((code, name), hash)| json!([code, name, hash]))
        .collect()
}

/// Tuple map keys cannot be JSON object keys, so rows are `[id code, name, hash]`.
fn digest_from_rows(
    snapshot: &str,
    value: Option<&Value>,
) -> Result<BTreeMap<(String, String), u64>, String> {
    let mut digest = BTreeMap::new();
    let Some(value) = value else {
        return Ok(digest);
    };
    let rows = value
        .as_array()
        .ok_or_else(|| format!("snapshot '{snapshot}' digest is not an array"))?;
    for row in rows {
        let parts = row
            .as_array()
            .filter(|parts| parts.len() == 3)
            .ok_or_else(|| format!("snapshot '{snapshot}' has a malformed digest row"))?;
        let code = parts[0]
            .as_str()
            .ok_or_else(|| format!("snapshot '{snapshot}' digest row has no id code"))?;
        let name = parts[1]
            .as_str()
            .ok_or_else(|| format!("snapshot '{snapshot}' digest row has no id name"))?;
        let hash = parts[2]
            .as_u64()
            .ok_or_else(|| format!("snapshot '{snapshot}' digest row has no hash"))?;
        digest.insert((code.to_string(), name.to_string()), hash);
    }
    Ok(digest)
}

/// Remove every `<session>-<pid>` dir beside `own` except `own` whose owner is gone. A live
/// owner's (another process running a session of the same name) is never touched, nor is any
/// while another process holds the session's life lock: its daemon may hold no lock on its dir
/// (one built before scratch dirs were owned).
fn remove_other_session_dirs(session_id: &str, own: &std::path::Path) {
    let Some(scratch) = own.parent() else {
        return;
    };
    if let Some(runtime) = scratch.parent() {
        let life = ba_supervisor::liveness::probe(&ba_supervisor::liveness::life_lock_path(
            runtime, session_id,
        ));
        if life.is_alive() && life.pid() != Some(std::process::id()) {
            return;
        }
    }
    let Ok(entries) = std::fs::read_dir(scratch) else {
        return;
    };
    let prefix = format!("{session_id}-");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) && entry.path() != own {
            remove_unowned_dir(&entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn drop_removes_every_other_snapshot_dir_of_the_session() {
        let session = format!("teartest-fix-lifecycle-drop{}", std::process::id());
        let other = scratch_dir().join(format!("{session}-1"));
        let another = scratch_dir().join(format!("{session}-2"));
        let other_session = scratch_dir().join(format!("{session}x-1"));
        for dir in [&other, &another, &other_session] {
            std::fs::create_dir_all(dir).expect("create dir");
            std::fs::write(dir.join("snap-0001.blend"), b"BLENDER").expect("write");
        }

        let state = SessionState::new(&session);
        let own = state.scratch_dir.clone();
        assert!(own.is_dir());
        drop(state);

        let (other_gone, another_gone, other_session_kept) =
            (!other.exists(), !another.exists(), other_session.exists());
        for dir in [&other, &another, &other_session] {
            let _ = std::fs::remove_dir_all(dir);
        }
        assert!(!own.exists(), "own dir removed");
        assert!(
            other_gone && another_gone,
            "the session's other dirs are removed"
        );
        assert!(other_session_kept, "another session's dir is kept");
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let path = std::env::temp_dir()
                .join(format!("baku-state-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(path.join("scratch")).expect("create scratch root");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn state_in(root: &Path, session: &str) -> SessionState {
        let dir = root
            .join("scratch")
            .join(format!("{session}-{}", std::process::id()));
        let owner = OwnedDir::create(&dir).expect("own scratch dir");
        SessionState::in_dir(session, owner)
    }

    fn digest(entries: &[(&str, &str, u64)]) -> BTreeMap<(String, String), u64> {
        entries
            .iter()
            .map(|(code, name, hash)| ((code.to_string(), name.to_string()), *hash))
            .collect()
    }

    fn snapshot(
        state: &SessionState,
        name: &str,
        bytes: &[u8],
        parent: Option<&str>,
        note: &str,
        id_digest: BTreeMap<(String, String), u64>,
    ) -> SnapshotMeta {
        let path = state.scratch_dir.join(format!("{name}.blend"));
        std::fs::write(&path, bytes).expect("write snapshot blob");
        SnapshotMeta {
            name: name.to_string(),
            path,
            parent: parent.map(str::to_string),
            note: note.to_string(),
            created_at: 1000.5,
            bytes: bytes.len() as u64,
            objects: 2,
            freestyle_scripts_trusted: state.freestyle_scripts_trusted,
            id_digest,
            file_seq: 0,
        }
    }

    #[test]
    fn saved_snapshots_restore_exactly_into_a_fresh_scratch() {
        let source_root = TempDir::new("snap-save");
        let target_root = TempDir::new("snap-load");
        let session = "teartest-snapshot-park";
        let mut state = state_in(source_root.path(), session);
        let first_bytes = b"BLENDER-first\x00\xff".to_vec();
        let second_bytes = b"BLENDER-second".to_vec();
        let first = snapshot(
            &state,
            "snap-0001",
            &first_bytes,
            None,
            "base",
            digest(&[("OB", "Cube", 7), ("ME", "Cube", 9)]),
        );
        let second = snapshot(
            &state,
            "snap-0002",
            &second_bytes,
            Some("snap-0001"),
            "second",
            digest(&[("OB", "Cube", 8)]),
        );
        state.snapshots.insert(first.name.clone(), first);
        state.snapshots.insert(second.name.clone(), second);
        state.snapshot_order = vec!["snap-0001".to_string(), "snap-0002".to_string()];
        state.current_snapshot = Some("snap-0002".to_string());
        state.snapshot_seq = 2;

        let logical = source_root.path().join("logical/checkpoints/1");
        let manifest = state.save_snapshots(&logical).expect("save snapshots");
        assert_eq!(manifest["format"], SNAPSHOTS_FORMAT);
        assert_eq!(manifest["pinned"], json!([]));
        assert_eq!(manifest["order"], json!(["snap-0001", "snap-0002"]));
        assert!(manifest.get("dir").is_none() && manifest.get("scratch_dir").is_none());
        // The caller's checkpoint metadata is the only manifest: no duplicate snapshots.json.
        assert!(!logical.join("snapshots.json").exists());
        assert_eq!(
            std::fs::read(logical.join(SNAPSHOTS_DIR).join("snap-0001.blend"))
                .expect("copied blob"),
            first_bytes
        );

        let mut restored = state_in(target_root.path(), session);
        let mut outside = manifest.clone();
        outside["snapshots"][0]["file"] = json!(logical.join("snap-0001.blend"));
        assert!(restored.load_snapshots(&logical, &outside).is_err());
        assert!(restored.snapshots.is_empty());
        let user_file = restored.scratch_dir.join("snap-0001.blend");
        std::fs::write(&user_file, b"user render output").expect("write user file");
        restored
            .load_snapshots(&logical, &manifest)
            .expect("load snapshots");

        assert_eq!(
            std::fs::read(&user_file).expect("user file"),
            b"user render output"
        );
        assert_eq!(
            restored.snapshot_order,
            ["snap-0001".to_string(), "snap-0002".to_string()]
        );
        assert_eq!(restored.snapshot_seq, 2);
        assert_eq!(restored.current_snapshot.as_deref(), Some("snap-0002"));
        let loaded = &restored.snapshots["snap-0001"];
        assert_eq!(loaded.parent, None);
        assert_eq!(loaded.note, "base");
        assert_eq!(loaded.created_at, 1000.5);
        assert_eq!(loaded.bytes, first_bytes.len() as u64);
        assert_eq!(
            loaded.id_digest,
            digest(&[("OB", "Cube", 7), ("ME", "Cube", 9)])
        );
        assert_ne!(loaded.path, user_file);
        assert_eq!(
            std::fs::read(&loaded.path).expect("restored blob"),
            first_bytes
        );
        assert_eq!(
            restored.snapshots["snap-0002"].parent.as_deref(),
            Some("snap-0001")
        );
    }

    /// A park written before file rollback (a manifest with no files and snapshots with no
    /// file_seq) loads: the journal starts empty, each snapshot's restore point at 0.
    #[test]
    fn a_park_from_before_file_rollback_loads_with_an_empty_journal() {
        let source_root = TempDir::new("snap-old-src");
        let target_root = TempDir::new("snap-old-dst");
        let session = "teartest-snapshot-old-park";
        let mut state = state_in(source_root.path(), session);
        let meta = snapshot(
            &state,
            "snap-0001",
            b"BLENDER-old",
            None,
            "",
            BTreeMap::new(),
        );
        state.snapshots.insert(meta.name.clone(), meta);
        state.snapshot_order = vec!["snap-0001".to_string()];
        let checkpoint = source_root.path().join("logical/checkpoints/1");
        let mut manifest = state.save_snapshots(&checkpoint).expect("save snapshots");
        // What dev's format wrote: no files, no file_seq.
        manifest.as_object_mut().unwrap().remove("files");
        for row in manifest["snapshots"].as_array_mut().unwrap() {
            row.as_object_mut().unwrap().remove("file_seq");
        }
        let mut restored = state_in(target_root.path(), session);
        restored
            .load_snapshots(&checkpoint, &manifest)
            .expect("an old park loads");
        assert_eq!(restored.snapshots["snap-0001"].file_seq, 0);
        assert!(restored.files.is_empty() && restored.files.next_seq() == 0);
    }

    #[test]
    fn a_snapshot_named_scene_does_not_overwrite_the_live_scene() {
        let source_root = TempDir::new("snap-scene-src");
        let target_root = TempDir::new("snap-scene-dst");
        let session = "teartest-snapshot-named-scene";
        let mut state = state_in(source_root.path(), session);
        let snapshot_bytes = b"BLENDER-named-scene".to_vec();
        let live_bytes = b"BLENDER-live-scene".to_vec();
        let meta = snapshot(
            &state,
            "scene",
            &snapshot_bytes,
            None,
            "scene",
            BTreeMap::new(),
        );
        state.snapshots.insert(meta.name.clone(), meta);
        state.snapshot_order = vec!["scene".to_string()];

        let checkpoint = source_root.path().join("logical/checkpoints/1");
        let manifest = state.save_snapshots(&checkpoint).expect("save snapshots");
        // checkpoint::save commits its exact copy after the snapshots; the blob must survive it.
        std::fs::write(checkpoint.join("scene.blend"), &live_bytes).expect("write live scene");
        assert_eq!(
            std::fs::read(checkpoint.join(SNAPSHOTS_DIR).join("scene.blend")).expect("blob"),
            snapshot_bytes
        );
        assert_eq!(
            std::fs::read(checkpoint.join("scene.blend")).expect("live scene"),
            live_bytes
        );

        let mut restored = state_in(target_root.path(), session);
        restored
            .load_snapshots(&checkpoint, &manifest)
            .expect("load snapshots");
        assert_eq!(
            std::fs::read(&restored.snapshots["scene"].path).expect("restored blob"),
            snapshot_bytes
        );
    }

    #[test]
    fn a_missing_blob_is_pinned_with_its_path_not_reported_as_stored() {
        let root = TempDir::new("snap-pin");
        let session = "teartest-snapshot-pinned";
        let mut state = state_in(root.path(), session);
        let missing = state.scratch_dir.join("snap-0001.blend");
        state.snapshots.insert(
            "snap-0001".to_string(),
            SnapshotMeta {
                name: "snap-0001".to_string(),
                path: missing.clone(),
                parent: None,
                note: String::new(),
                created_at: 1.0,
                bytes: 7,
                objects: 0,
                freestyle_scripts_trusted: false,
                id_digest: BTreeMap::new(),
                file_seq: 0,
            },
        );
        state.snapshot_order = vec!["snap-0001".to_string()];

        let logical = root.path().join("logical");
        let manifest = state.save_snapshots(&logical).expect("save snapshots");
        assert!(manifest["snapshots"][0]["file"].is_null());
        let pinned = missing.to_string_lossy().to_string();
        assert_eq!(
            manifest["pinned"][0]["path"].as_str(),
            Some(pinned.as_str())
        );
        assert!(!logical.join(SNAPSHOTS_DIR).join("snap-0001.blend").exists());
    }

    #[test]
    fn load_of_a_missing_blob_fails_without_touching_the_session() {
        let source_root = TempDir::new("snap-miss-src");
        let target_root = TempDir::new("snap-miss-dst");
        let session = "teartest-snapshot-missing";
        let mut state = state_in(source_root.path(), session);
        let meta = snapshot(&state, "snap-0001", b"BLENDER", None, "", BTreeMap::new());
        state.snapshots.insert(meta.name.clone(), meta);
        state.snapshot_order = vec!["snap-0001".to_string()];
        state.current_snapshot = Some("snap-0001".to_string());
        let logical = source_root.path().join("logical");
        let manifest = state.save_snapshots(&logical).expect("save snapshots");
        std::fs::remove_file(logical.join(SNAPSHOTS_DIR).join("snap-0001.blend"))
            .expect("remove blob");

        let mut restored = state_in(target_root.path(), session);
        let error = restored
            .load_snapshots(&logical, &manifest)
            .expect_err("missing blob");
        assert!(error.contains("snap-0001"), "{error}");
        assert!(restored.snapshots.is_empty());
        assert!(restored.snapshot_order.is_empty());
        assert_eq!(restored.snapshot_seq, 0);
    }
}
