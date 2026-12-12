//! Checkpoint of a parked logical session: one exact .blend copy plus the session state a fresh
//! worker cannot rebuild from the file alone (filepath, dirty flag, frame, active scene and view
//! layer, object count, content digest and the snapshot index).
//!
//! [`save`] writes the live scene with [`BlenderEngine::file_save_exact`], never `session.save`:
//! the exact writer runs no pre-save steps, drops no zero-user datablock and leaves the session's
//! filepath and dirty flag alone. [`restore`] verifies that copy byte for byte and loads it with
//! `BlenderEngine::file_open_copy` (a recovery read: it never runs a script and keeps the recorded
//! filepath), then puts the session state back. Nothing here executes a script or resurrects a
//! pointer from the parked process; every value is data from the file or the metadata.
//!
//! Storage is the caller's: `dir` is a new checkpoint epoch directory of the logical session. The
//! supervisor publishes the returned metadata as the manifest once the files are committed and
//! keeps admission closed until this process exits, so a failed save leaves an unreferenced
//! staging dir to discard.

use crate::SessionState;
use ba_protocol::BaConfig;
use blender_sys::BlenderEngine;
use serde_json::{Map, Value, json};
use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::Hasher;
use std::path::{Component, Path};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The exact-scene copy inside the checkpoint dir. `meta["scene_file"]` may name another plain
/// file there, never a path.
const SCENE_FILE: &str = "scene.blend";

/// Version of the metadata [`save`] returns and [`restore`] reads.
const FORMAT: u64 = 1;

/// What a scene reports about itself, read once before the save and once after the restore.
struct Identity {
    scene: String,
    frame: i64,
    objects: i64,
    /// bpy.data.filepath: empty for a scene that was never opened from or saved to a file.
    filepath: String,
    /// The headless active view layer (the first of `scene.view_layers`); None when it cannot be
    /// read. Recorded so a restore never silently loads a different one.
    view_layer: Option<String>,
    /// Camera object names, so the recorded digest is the one `session.info` reports.
    cameras: Vec<String>,
}

// ---------------------------------------------------------------------------
// Park
// ---------------------------------------------------------------------------

/// Write a checkpoint of the live scene into `dir` and return its metadata.
///
/// The pending depsgraph evaluation is flushed first (it writes animated values back into the
/// originals, so an unflushed scene is not the scene the user sees). Eligibility is checked next:
/// a scene that does not round-trip must be pinned, not parked (the resident quota is the
/// supervisor's, not this module's).
/// On success the directory holds `scene.blend` (owner-only, flushed, renamed into place) and the
/// session's snapshots, and the returned metadata records everything the fresh worker must verify.
/// On any error the staging file is removed and no manifest is returned; the caller keeps
/// admission closed, discards the staging dir, pins the session and reports the reason.
pub fn save(
    dir: &Path,
    engine: &BlenderEngine,
    state: &mut SessionState,
    config: &BaConfig,
) -> Result<Value, String> {
    let tmp = dir.join(format!(".{SCENE_FILE}.{}.tmp", std::process::id()));
    let out = save_into(&tmp, dir, engine, state, config);
    if out.is_err() {
        // A failed park commits nothing: the staging file is ours to remove.
        let _ = std::fs::remove_file(&tmp);
    }
    out
}

fn save_into(
    tmp: &Path,
    dir: &Path,
    engine: &BlenderEngine,
    state: &mut SessionState,
    config: &BaConfig,
) -> Result<Value, String> {
    if !dir.is_dir() {
        return Err(format!(
            "checkpoint: staging dir {} does not exist; parks write a new epoch dir",
            dir.display()
        ));
    }
    let scene_file = dir.join(SCENE_FILE);
    if scene_file.exists() {
        return Err(format!(
            "checkpoint: {} already exists; a park never overwrites a committed epoch",
            scene_file.display()
        ));
    }

    crate::eval::flush(engine, state).map_err(|e| {
        format!(
            "checkpoint: pending scene evaluation could not be flushed: {}",
            e.message
        )
    })?;
    crate::eligibility::check(engine)?;
    let identity = read_identity(engine)?;

    let started = Instant::now();
    let written = engine.file_save_exact(tmp).map_err(|e| {
        format!(
            "checkpoint: exact save of the scene to {} failed: {} (check free space and permissions; the session stays live)",
            tmp.display(),
            e.message
        )
    })?;
    private(tmp).map_err(|e| format!("checkpoint: could not restrict {}: {e}", tmp.display()))?;
    sync_file(tmp).map_err(|e| format!("checkpoint: could not flush {}: {e}", tmp.display()))?;

    let raw = std::fs::read(tmp)
        .map_err(|e| format!("checkpoint: could not read back {}: {e}", tmp.display()))?;
    if raw.len() as u64 != written {
        return Err(format!(
            "checkpoint: {} holds {} bytes, the exact save reported {written}",
            tmp.display(),
            raw.len()
        ));
    }
    let digest = digest_of(&raw, &identity.cameras)
        .map_err(|e| format!("checkpoint: could not digest {}: {e}", tmp.display()))?;
    let snapshots = state.save_snapshots(dir).map_err(|e| {
        format!("checkpoint: could not move the session's snapshots into the checkpoint: {e}")
    })?;
    // The scratch dir this process owns dies at exit: a snapshot whose blob is not in the
    // checkpoint would be lost, so a park must not commit that checkpoint.
    if let Some(pinned) = snapshots.get("pinned").and_then(Value::as_array)
        && !pinned.is_empty()
    {
        let names: Vec<&str> = pinned
            .iter()
            .filter_map(|row| row.get("name").and_then(Value::as_str))
            .collect();
        return Err(format!(
            "checkpoint: {} snapshot blob(s) are missing ({}); the checkpoint would lose them, so the session stays live and must be pinned",
            pinned.len(),
            names.join(", ")
        ));
    }

    std::fs::rename(tmp, &scene_file)
        .map_err(|e| format!("checkpoint: could not commit {}: {e}", scene_file.display()))?;
    // The rename is only durable once its directory is on disk; the caller publishes the manifest
    // after this returns.
    sync_dir(dir).map_err(|e| format!("checkpoint: could not flush {}: {e}", dir.display()))?;

    let (version, commit, date) = crate::BUILD
        .get()
        .copied()
        .unwrap_or(("unknown", "unknown", "unknown"));
    let lib_patch = blender_sys::lib_patch();
    Ok(json!({
        "format": FORMAT,
        "scene_file": SCENE_FILE,
        "bytes": raw.len(),
        "checksum": checksum(&raw),
        "digest": digest,
        "objects": identity.objects,
        // The supervisor's parking manifest reads `file` to protect an unsaved scene from its
        // byte budget and TTL: an empty path here must never be collected.
        "file": identity.filepath,
        "dirty": state.dirty,
        "frame": identity.frame,
        "scene": identity.scene,
        "view_layer": identity.view_layer,
        "command_count": state.command_count,
        "gpu_capable": engine.gpu_enabled(),
        "blender_version": engine.version(),
        "lib_patch": lib_patch,
        "build": {
            "version": version,
            "commit": commit,
            "date": date,
            "lib": blender_sys::loaded_lib_path(),
            "lib_patch": lib_patch,
        },
        "config": config_record(config),
        "source": source_state(&identity.filepath),
        "snapshots": snapshots,
        "created_at": now_epoch(),
        "elapsed_ms": (started.elapsed().as_secs_f64() * 100_000.0).round() / 100.0,
    }))
}

// ---------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------

/// Restore a parked session from the checkpoint in `dir` into this (fresh) worker.
///
/// The manifest is checked before Blender is touched: format, scene file, byte checksum, Blender
/// version, shim patch and rendering capability. The copy is then opened with a recovery read and
/// the recorded state is restored and verified (filepath, scene, frame, view layer, object count),
/// together with dirty, the command count and the snapshot index. A mismatch fails the restore:
/// the worker must be shut down and the checkpoint kept, never reported as the current scene.
///
/// `config` is the worker's effective config; the caller reapplies its session-only overrides
/// after this returns (they are recorded in `meta["config"]` for comparison).
pub fn restore(
    dir: &Path,
    meta: &Value,
    engine: &BlenderEngine,
    state: &mut SessionState,
    _config: &BaConfig,
) -> Result<(), String> {
    let fields = fields(meta)?;
    if fields.get("format").and_then(Value::as_u64) != Some(FORMAT) {
        return Err(format!(
            "checkpoint: unsupported metadata format {:?}; this build writes {FORMAT}",
            fields.get("format")
        ));
    }
    let scene_file = checked_scene_file(fields)?;
    let path = dir.join(&scene_file);
    let expected_bytes = meta_u64(fields, "bytes")?;
    let expected_checksum = meta_str(fields, "checksum")?.to_string();
    let expected = expected_identity(fields)?;
    check_build(
        fields,
        &engine.version(),
        blender_sys::lib_patch().as_deref(),
    )?;
    check_capability(fields, engine.gpu_enabled())?;

    let raw = std::fs::read(&path)
        .map_err(|e| format!("checkpoint: could not read {}: {e}", path.display()))?;
    if raw.len() as u64 != expected_bytes {
        return Err(format!(
            "checkpoint: {} holds {} bytes, the manifest records {expected_bytes}",
            path.display(),
            raw.len()
        ));
    }
    if checksum(&raw) != expected_checksum {
        return Err(format!(
            "checkpoint: the content checksum of {} does not match the manifest; the copy is corrupt or was replaced",
            path.display()
        ));
    }

    // The snapshot manifest must be here too; a checkpoint without it cannot restore the history.
    // It is the value save_snapshots returned, which load_snapshots takes as its meta.
    let snapshots = fields.get("snapshots").ok_or_else(|| {
        "checkpoint: metadata has no 'snapshots' manifest; the checkpoint cannot restore the session's snapshots"
            .to_string()
    })?;

    engine.file_open_copy(&path).map_err(|e| {
        format!(
            "checkpoint: could not open {}: {}; the checkpoint stays, do not edit or discard it",
            path.display(),
            e.message
        )
    })?;

    // A copy reports the file it was taken in; enforce it, and the frame, when the recovery read
    // did not (it usually does: both are saved in the file).
    let got = read_identity(engine)?;
    if got.filepath != expected.filepath {
        restore_filepath(engine, &expected.filepath)?;
    }
    if got.frame != expected.frame {
        restore_frame(engine, expected.frame)?;
    }

    // Everything the file cannot carry is the session's, not Blender's.
    state.eval_pending = None;
    state.oracle_cache = None;
    state.shot_tiles = Default::default();
    state.shutdown_requested = false;
    state.dirty = meta_bool(fields, "dirty")?;
    state.command_count = meta_u64(fields, "command_count")?;
    // Snapshot blobs, parents, order, current, sequence and digests, back under the new scratch dir.
    state.load_snapshots(dir, snapshots)?;

    verify_identity(&expected, &read_identity(engine)?)
}

fn restore_filepath(engine: &BlenderEngine, expected: &str) -> Result<(), String> {
    engine
        .file_set_filepath((!expected.is_empty()).then_some(expected))
        .map_err(|e| {
            format!(
                "checkpoint: could not restore the .blend filepath '{expected}': {}",
                e.message
            )
        })?;
    let now = engine.file_path();
    if now != expected {
        return Err(format!(
            "checkpoint: filepath did not restore: the checkpoint records '{expected}', the worker reports '{now}'"
        ));
    }
    Ok(())
}

fn restore_frame(engine: &BlenderEngine, expected: i64) -> Result<(), String> {
    let frame = i32::try_from(expected)
        .map_err(|_| format!("checkpoint: frame {expected} is outside Blender's frame range"))?;
    engine
        .scene_set_frame(frame)
        .map_err(|e| format!("checkpoint: could not restore frame {frame}: {}", e.message))
}

// ---------------------------------------------------------------------------
// Scene identity
// ---------------------------------------------------------------------------

fn read_identity(engine: &BlenderEngine) -> Result<Identity, String> {
    let raw = engine
        .scene_inspect_json()
        .map_err(|e| format!("checkpoint: could not inspect the scene: {}", e.message))?;
    let report: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("checkpoint: scene.inspect returned invalid JSON: {e}"))?;
    let mut identity = identity_from_inspect(&report)?;
    identity.filepath = engine.file_path();
    identity.view_layer = view_layers(engine).into_iter().next();
    Ok(identity)
}

/// The scene fields a checkpoint verifies, from the shim's scene.inspect report.
fn identity_from_inspect(report: &Value) -> Result<Identity, String> {
    let scene = report
        .get("scene_name")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "checkpoint: scene.inspect reported no 'scene_name'".to_string())?;
    let frame = report
        .get("frame_current")
        .and_then(Value::as_i64)
        .ok_or_else(|| "checkpoint: scene.inspect reported no 'frame_current'".to_string())?;
    let objects = report
        .get("objects_total")
        .and_then(Value::as_i64)
        .ok_or_else(|| "checkpoint: scene.inspect reported no 'objects_total'".to_string())?;
    let cameras = report
        .get("objects")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|row| row.get("type").and_then(Value::as_str) == Some("CAMERA"))
                .filter_map(|row| row.get("name").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(Identity {
        scene,
        frame,
        objects,
        filepath: String::new(),
        view_layer: None,
        cameras,
    })
}

/// `scene.view_layers` names, in order: the headless active view layer is the first.
fn view_layers(engine: &BlenderEngine) -> Vec<String> {
    engine
        .rna_get_json("scene.view_layers")
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.as_array().cloned())
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The manifest's recorded identity.
fn expected_identity(fields: &Map<String, Value>) -> Result<Identity, String> {
    Ok(Identity {
        scene: meta_str(fields, "scene")?.to_string(),
        frame: meta_i64(fields, "frame")?,
        objects: meta_i64(fields, "objects")?,
        filepath: meta_path(fields)?.to_string(),
        view_layer: fields
            .get("view_layer")
            .and_then(Value::as_str)
            .map(str::to_string),
        cameras: Vec::new(),
    })
}

fn verify_identity(expected: &Identity, got: &Identity) -> Result<(), String> {
    for (field, want, have) in [
        ("filepath", &expected.filepath, &got.filepath),
        ("scene", &expected.scene, &got.scene),
    ] {
        if want != have {
            return Err(format!(
                "checkpoint: restored {field} '{have}' does not match the checkpoint's '{want}'"
            ));
        }
    }
    if got.frame != expected.frame {
        return Err(format!(
            "checkpoint: restored frame {} does not match the checkpoint's {}",
            got.frame, expected.frame
        ));
    }
    if got.objects != expected.objects {
        return Err(format!(
            "checkpoint: restored scene has {} objects, the checkpoint recorded {}",
            got.objects, expected.objects
        ));
    }
    if let Some(view_layer) = &expected.view_layer
        && got.view_layer.as_deref() != Some(view_layer.as_str())
    {
        return Err(format!(
            "checkpoint: restored view layer {:?} does not match the checkpoint's '{view_layer}'",
            got.view_layer
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Content digest and manifest checks
// ---------------------------------------------------------------------------

/// The checkpoint's content digest: the scene hash `session.info digest=true` reports for the same
/// camera list, and the number of hashed datablocks.
fn digest_of(raw: &[u8], cameras: &[String]) -> Result<Value, String> {
    let digest = crate::blend_digest::digest_blend(raw, cameras)?;
    let cameras: Map<String, Value> = digest
        .cameras
        .iter()
        .filter(|(_, camera)| camera.isolated)
        .map(|(name, camera)| (name.clone(), json!(format!("{:016x}", camera.local))))
        .collect();
    Ok(json!({
        "scene": format!("{:016x}", digest.global),
        "cameras": cameras,
        "datablocks": digest.datablocks,
    }))
}

/// A byte checksum of the exact copy: the file never changes once committed, so equal checksums
/// mean the worker loads the bytes the parked process wrote.
fn checksum(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    format!("{:016x}", hasher.finish())
}

/// The metadata object, either the value [`save`] returned or a manifest that stores it under
/// `"checkpoint"`.
fn fields(meta: &Value) -> Result<&Map<String, Value>, String> {
    let top = meta
        .as_object()
        .ok_or_else(|| "checkpoint: metadata is not a JSON object".to_string())?;
    if let Some(inner) = top.get("checkpoint").and_then(Value::as_object) {
        return Ok(inner);
    }
    Ok(top)
}

fn checked_scene_file(fields: &Map<String, Value>) -> Result<String, String> {
    let name = fields
        .get("scene_file")
        .and_then(Value::as_str)
        .unwrap_or(SCENE_FILE);
    let mut parts = Path::new(name).components();
    let plain = matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none();
    if name.is_empty() || !plain {
        return Err(format!(
            "checkpoint: scene file '{name}' must be a plain file name inside the checkpoint dir"
        ));
    }
    Ok(name.to_string())
}

fn check_build(
    fields: &Map<String, Value>,
    blender: &str,
    lib_patch: Option<&str>,
) -> Result<(), String> {
    let recorded = meta_str(fields, "blender_version")?;
    if recorded != blender {
        return Err(format!(
            "checkpoint: written by Blender {recorded}, this worker runs {blender}; a parked session resumes only on the build it was parked with"
        ));
    }
    if let Some(recorded_patch) = fields.get("lib_patch").and_then(Value::as_str) {
        let current = lib_patch.unwrap_or("");
        if recorded_patch != current {
            return Err(format!(
                "checkpoint: written with ba lib patch {recorded_patch}, this worker has {}; restore refuses a different shim",
                if current.is_empty() { "none" } else { current }
            ));
        }
    }
    Ok(())
}

fn check_capability(fields: &Map<String, Value>, gpu: bool) -> Result<(), String> {
    match (meta_bool(fields, "gpu_capable")?, gpu) {
        (true, false) => Err(
            "checkpoint: parked in a GPU-capable session; this worker is GPU-free, and a session's rendering capability never changes under it"
                .to_string(),
        ),
        (false, true) => Err(
            "checkpoint: parked in a GPU-free session; this worker is GPU-capable, and a session's rendering capability never changes under it"
                .to_string(),
        ),
        _ => Ok(()),
    }
}

/// The .blend the session was parked in: `file` in the returned metadata (the supervisor's
/// parking manifest reads that key), `filepath` in an older one. Null or absent-ish means an
/// unsaved scene.
fn meta_path(fields: &Map<String, Value>) -> Result<&str, String> {
    for key in ["file", "filepath"] {
        match fields.get(key) {
            Some(Value::String(path)) => return Ok(path),
            Some(Value::Null) => return Ok(""),
            Some(_) => return Err(format!("checkpoint: metadata '{key}' is not a string")),
            None => {}
        }
    }
    Err("checkpoint: metadata has no .blend file path ('file')".to_string())
}

fn meta_value<'a>(fields: &'a Map<String, Value>, key: &str) -> Result<&'a Value, String> {
    fields
        .get(key)
        .ok_or_else(|| format!("checkpoint: metadata has no '{key}'"))
}

fn meta_str<'a>(fields: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    meta_value(fields, key)?
        .as_str()
        .ok_or_else(|| format!("checkpoint: metadata '{key}' is not a string"))
}

fn meta_u64(fields: &Map<String, Value>, key: &str) -> Result<u64, String> {
    meta_value(fields, key)?
        .as_u64()
        .ok_or_else(|| format!("checkpoint: metadata '{key}' is not an unsigned integer"))
}

fn meta_i64(fields: &Map<String, Value>, key: &str) -> Result<i64, String> {
    meta_value(fields, key)?
        .as_i64()
        .ok_or_else(|| format!("checkpoint: metadata '{key}' is not an integer"))
}

fn meta_bool(fields: &Map<String, Value>, key: &str) -> Result<bool, String> {
    meta_value(fields, key)?
        .as_bool()
        .ok_or_else(|| format!("checkpoint: metadata '{key}' is not a boolean"))
}

/// The session-only config that shapes this worker, recorded so the caller can reapply it over the
/// latest persisted config and compare capabilities across a restore.
fn config_record(config: &BaConfig) -> Value {
    json!({
        "gpu": serde_json::to_value(config.gpu).unwrap_or(Value::Null),
        "default_engine": config.default_engine,
        "cycles_device": config.cycles_device,
        "gpu_slots": config.gpu_slots,
        "gpu_min_free_mib": config.gpu_min_free_mib,
        "gpu_slots_for_cpu_renders": config.gpu_slots_for_cpu_renders,
        "gpu_priority": config.gpu_priority,
    })
}

/// Size and mtime of the .blend the session was parked in, so the caller can tell whether the file
/// changed underneath the checkpoint while it was parked.
fn source_state(filepath: &str) -> Value {
    if filepath.is_empty() {
        return Value::Null;
    }
    let Ok(meta) = std::fs::metadata(filepath) else {
        return Value::Null;
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    json!({
        "path": filepath,
        "size": meta.len(),
        "mtime": (mtime * 1e6).round() / 1e6,
    })
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

fn sync_file(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

/// Flush a directory entry (the committed rename). Directory fsync is unsupported on some
/// filesystems/platforms (EINVAL/ENOTSUP); that is not an I/O failure, any other error is.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    match File::open(dir).and_then(|file| file.sync_all()) {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.raw_os_error(), Some(22) | Some(45) | Some(95)) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object")
    }

    fn identity(filepath: &str, scene: &str, frame: i64, objects: i64) -> Identity {
        Identity {
            scene: scene.to_string(),
            frame,
            objects,
            filepath: filepath.to_string(),
            view_layer: Some("ViewLayer".to_string()),
            cameras: Vec::new(),
        }
    }

    #[test]
    fn checksum_is_stable_and_detects_a_changed_byte() {
        let bytes = b"BLENDER-v503 check";
        assert_eq!(checksum(bytes), checksum(bytes));
        let mut changed = bytes.to_vec();
        changed[3] ^= 1;
        assert_ne!(checksum(bytes), checksum(&changed));
        assert_eq!(checksum(bytes).len(), 16);
    }

    #[test]
    fn scene_file_must_be_a_plain_name_inside_the_dir() {
        let found = meta(json!({"scene_file": "scene.blend"}));
        assert_eq!(checked_scene_file(&found).unwrap(), "scene.blend");
        let found = meta(json!({}));
        assert_eq!(checked_scene_file(&found).unwrap(), SCENE_FILE);
        for bad in ["", ".", "..", "../scene.blend", "a/b", "/tmp/scene.blend"] {
            let found = meta(json!({"scene_file": bad}));
            assert!(checked_scene_file(&found).is_err(), "{bad:?} is refused");
        }
    }

    #[test]
    fn metadata_may_live_under_checkpoint() {
        let nested = json!({"session": "shot04", "checkpoint": {"format": FORMAT}});
        assert_eq!(fields(&nested).unwrap()["format"], json!(FORMAT));
        let flat = json!({"format": FORMAT});
        assert_eq!(fields(&flat).unwrap()["format"], json!(FORMAT));
        assert!(fields(&json!([])).is_err());
    }

    #[test]
    fn build_and_capability_must_match_before_blender_is_touched() {
        let found = meta(json!({
            "blender_version": "5.3.0",
            "lib_patch": "abc123",
            "gpu_capable": true,
        }));
        assert!(check_build(&found, "5.3.0", Some("abc123")).is_ok());
        assert!(check_build(&found, "5.2.0", Some("abc123")).is_err());
        assert!(check_build(&found, "5.3.0", Some("def456")).is_err());
        assert!(check_build(&meta(json!({})), "5.3.0", None).is_err());
        let found = meta(json!({"blender_version": "5.3.0", "gpu_capable": true}));
        assert!(check_capability(&found, true).is_ok());
        assert!(check_capability(&found, false).is_err());
        assert!(check_capability(&meta(json!({"gpu_capable": false})), true).is_err());
        assert!(check_capability(&meta(json!({})), true).is_err());
    }

    #[test]
    fn identity_mismatch_names_the_field() {
        let expected = identity("/work/shot.blend", "Scene", 42, 3);
        assert!(verify_identity(&expected, &expected).is_ok());
        let mut got = identity("/work/other.blend", "Scene", 42, 3);
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("filepath")
        );
        got.filepath = expected.filepath.clone();
        got.frame = 1;
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("frame")
        );
        got.frame = 42;
        got.objects = 2;
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("objects")
        );
        got.objects = 3;
        got.view_layer = None;
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("view layer")
        );
        got.view_layer = Some("RenderLayer".to_string());
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("view layer")
        );
        got.view_layer = expected.view_layer.clone();
        got.scene = "Other".to_string();
        assert!(
            verify_identity(&expected, &got)
                .unwrap_err()
                .contains("scene")
        );
    }

    #[test]
    fn expected_identity_reads_the_recorded_scene_state() {
        let found = meta(json!({
            "scene": "Scene",
            "frame": 12,
            "objects": 7,
            "file": "/work/shot.blend",
            "view_layer": "ViewLayer",
        }));
        let scene = expected_identity(&found).unwrap();
        assert_eq!(scene.scene, "Scene");
        assert_eq!(scene.frame, 12);
        assert_eq!(scene.objects, 7);
        assert_eq!(scene.filepath, "/work/shot.blend");
        assert_eq!(scene.view_layer.as_deref(), Some("ViewLayer"));
        // An unsaved scene records an empty filepath and no view layer; both are valid.
        let found = meta(json!({
            "scene": "Scene", "frame": 1, "objects": 0, "file": "", "view_layer": null,
        }));
        let scene = expected_identity(&found).unwrap();
        assert!(scene.filepath.is_empty());
        assert!(scene.view_layer.is_none());
        // Older metadata spelled it `filepath`; both are read, a manifest without either is not.
        let found = meta(json!({
            "scene": "Scene", "frame": 1, "objects": 0, "filepath": "/work/a.blend",
        }));
        assert_eq!(expected_identity(&found).unwrap().filepath, "/work/a.blend");
        assert!(expected_identity(&meta(json!({"scene": "Scene"}))).is_err());
    }

    #[test]
    fn inspect_report_supplies_scene_frame_objects_and_cameras() {
        let report = json!({
            "scene_name": "Scene",
            "frame_current": 24,
            "objects_total": 5,
            "objects": [
                {"name": "Cam", "type": "CAMERA"},
                {"name": "Box", "type": "MESH"},
                {"name": "Cam2", "type": "CAMERA"},
            ],
        });
        let scene = identity_from_inspect(&report).unwrap();
        assert_eq!(scene.scene, "Scene");
        assert_eq!(scene.frame, 24);
        assert_eq!(scene.objects, 5);
        assert_eq!(scene.cameras, ["Cam", "Cam2"]);
        assert!(identity_from_inspect(&json!({"scene_name": "Scene"})).is_err());
    }

    #[test]
    fn digest_refuses_bytes_that_are_not_a_blend_file() {
        assert!(digest_of(b"not a blend file at all", &[]).is_err());
    }
}
