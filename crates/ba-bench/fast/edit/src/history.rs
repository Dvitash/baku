//! Same film as the native packet test. No scene evaluation: the .blend
//! fixtures stand for immutable registrations, not valid Blender documents.
use anyhow::{Result, ensure};
use ba_edit::{Project, Timeline};
use image::{Rgb, RgbImage};
use serde_json::{Value, json};
use std::{fs, path::Path};

pub fn check(root: &Path) -> Result<Value> {
    let p = Project::open(root)?;
    let first = p.snapshot_save(2, "mark", "v1")?;
    let metadata = fs::metadata(root.join("history/revisions/3.json"))?.len();
    ensure!(metadata < 8192, "snapshot grew beyond a metadata record");
    let source = root.join("room.blend");
    let texture = root.join("poster.png");
    fs::write(&source, b"BLENDER: fixture A")?;
    RgbImage::from_pixel(160, 90, Rgb([184, 21, 12])).save(&texture)?;
    let register = json!({"op":"scene.set","id":"room","path":"room.blend","scene":"Room",
        "camera":"Cam","available":[-12,20],"dependencies":["art"],"settings":{"canvas":[160,90],"samples":2}});
    let asset = json!({"op":"media.set","id":"art","path":"poster.png","kind":"title"});
    let v4=p.apply(3,"register",serde_json::from_value(json!([
        asset,register,
        {"op":"take.add","shot":"insert","take":"art","media":{"scene":"room","available":[-12,20],
            "source":{"kind":"image","media":"art"}}},
        {"op":"timeline.add","id":"phone-cut","copy_from":"main"}
    ]))?)?;
    let sealed = p.scene("room")?;
    fs::write(&source, b"BLENDER: fixture B")?;
    RgbImage::from_pixel(160, 90, Rgb([12, 93, 184])).save(&texture)?;
    let v5 = p.apply(
        4,
        "regrade",
        serde_json::from_value(json!([
            asset,register,
            {"op":"timeline.select","id":"phone-cut"},
            {"op":"take.pick","shot":"insert","take":"art"},
            {"op":"grade.set","grade":{"exposure_milli_ev":350}},
            {"op":"mastering.set","mastering":{"gain_ratio":[4,5]}}
        ]))?,
    )?;
    fs::remove_file(&source)?;
    fs::remove_file(&texture)?;
    let moved = root.with_file_name("relocated");
    fs::rename(root, &moved)?;
    let p = Project::open(&moved)?;
    let active: Timeline = p.snapshot()?;
    let take = active.selected("insert")?;
    let origin = p.take_scene(take)?.unwrap();
    ensure!(
        origin.blend == sealed.blend
            && origin.revision == 4
            && p.scene("room")?.blend != origin.blend,
        "floating take"
    );
    ensure!(
        fs::read(p.check_blob(&origin.blend)?)? == b"BLENDER: fixture A",
        "lost original"
    );
    ensure!(
        active.shots["insert"].pick == "art" && p.timeline("main")?.shots["insert"].pick == "green",
        "cut isolation"
    );
    let diff = p.snapshot_diff("v1", None)?;
    ensure!(
        diff.media == ["art"]
            && diff.scenes == ["room"]
            && diff.shots == ["insert"]
            && diff.timelines == ["phone-cut"],
        "bad snapshot diff {diff:?}"
    );
    // Make media physically unavailable. Every history operation must still
    // work, including after closing and reopening the project.
    let media = moved.join("media");
    let parked = moved.join("offline");
    fs::rename(&media, &parked)?;
    ensure!(p.undo(5, "u1")?.root == v4.root, "undo latest");
    let p = Project::open(&moved)?;
    ensure!(p.undo(6, "u2")?.root == first.root, "undo registration");
    ensure!(
        p.redo(7, "r1")?.root == v4.root && p.redo(8, "r2")?.root == v5.root,
        "redo"
    );
    ensure!(
        p.snapshot_restore(9, "restore", "v1")?.root == first.root,
        "restore"
    );
    ensure!(
        p.undo(10, "undo-restore")?.root == v5.root,
        "restore itself must be undoable"
    );
    ensure!(
        p.redo(8, "r2")?.revision == 9 && !media.exists(),
        "idempotent redo changed state or copied media"
    );
    ensure!(
        p.deltas(0, 32)?
            .iter()
            .map(|d| d.committed.revision)
            .eq(1..=11),
        "missing or unordered deltas"
    );
    fs::rename(parked, media)?;
    let art = p.asset_index("art")?;
    let sound = p.asset_index("stem:pass")?;
    ensure!(
        art.thumbnail_pages.len() == 1
            && sound.duration_samples == Some(24000)
            && sound.peak_levels.len() > 1,
        "missing asset index"
    );
    Ok(
        json!({"snapshot_bytes":metadata,"history_offline":true,"relocated":true,"undo":3,"redo":2,
        "revisions":11,"scene_revision":origin.revision,"audio_peak_levels":sound.peak_levels.len(),"diff":diff}),
    )
}
