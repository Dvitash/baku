use anyhow::Result;
use ba_edit::{Op, Project, Timeline};
use serde_json::json;
use std::{fs, sync::Barrier};

#[test]
fn offline_history_keeps_independent_cuts_and_revision_order() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("project");
    fs::create_dir(&dir)?;
    let p = Project::open(&dir)?;
    let base = p.init(Timeline {
        canvas: [64, 40],
        ..Default::default()
    })?;
    fs::write(dir.join("scene.blend"), b"revision A")?;
    fs::write(dir.join("ref"), b"artwork A")?;
    let ops = serde_json::from_value(json!([
        {"op":"media.set","id":"art","path":"ref","kind":"reference"},
        {"op":"scene.set","id":"S","path":"scene.blend","scene":"Room","camera":"Cam","available":[-12,60],
            "settings":{"canvas":[64,40]},"dependencies":["art"]},
        {"op":"take.add","shot":"opening","take":"A","media":{"scene":"S","available":[-12,60],"source":{"kind":"solid","rgb":[1,2,3]}}},
        {"op":"take.add","shot":"opening","take":"B","media":{"scene":"S","available":[-12,60],"source":{"kind":"solid","rgb":[4,5,6]}}},
        {"op":"clip.set","clip":{"id":"c","shot":"opening","at":[0,48]}},
        {"op":"timeline.add","id":"v1","copy_from":"main"}
    ]))?;
    let first = p.apply(0, "register", ops)?;
    p.snapshot_save(1, "mark", "first")?;
    fs::write(dir.join("scene.blend"), b"revision B")?;
    fs::write(dir.join("ref"), b"artwork B")?;
    let next=p.apply(2,"revision",serde_json::from_value(json!([
        {"op":"media.set","id":"art","path":"ref","kind":"reference"},
        {"op":"scene.set","id":"S","path":"scene.blend","scene":"Room","camera":"B","available":[-12,60],
            "settings":{"canvas":[64,40]},"dependencies":["art"]},
        {"op":"timeline.select","id":"v1"},
        {"op":"take.pick","shot":"opening","take":"B"},
        {"op":"clip.set","clip":{"id":"c","shot":"opening","at":[0,48],"ramp":[[0,0],[24,12],[48,48]]}},
        {"op":"grade.set","grade":{"exposure_milli_ev":500}},
        {"op":"mastering.set","mastering":{"gain_ratio":[3,4]}}
    ]))?)?;
    p.snapshot_save(3, "mark2", "second")?;
    let diff = p.snapshot_diff("first", Some("second"))?;
    assert_eq!(diff.scenes, ["S"]);
    assert_eq!(diff.media, ["art"]);
    assert_eq!(diff.timelines, ["v1"]);
    assert_eq!(diff.shots, ["opening"]);
    assert_eq!(p.timeline("main")?.shots["opening"].pick, "A");
    let moved = tmp.path().join("relocated");
    fs::remove_file(dir.join("scene.blend"))?;
    fs::remove_file(dir.join("ref"))?;
    fs::rename(&dir, &moved)?;
    fs::rename(moved.join("media"), tmp.path().join("absent"))?;
    let p = Project::open(&moved)?;
    assert_eq!(p.undo(4, "u1")?.root, first.root);
    assert_eq!(p.undo(5, "u2")?.root, base.root);
    assert!(p.undo(6, "past").is_err());
    let p = Project::open(&moved)?;
    assert_eq!(p.redo(6, "r1")?.root, first.root);
    assert_eq!(p.redo(7, "r2")?.root, next.root);
    assert_eq!(p.snapshot_restore(8, "restore", "first")?.root, first.root);
    assert_eq!(p.undo(9, "undo-restore")?.root, next.root);
    assert_eq!(p.undo(4, "u1")?.revision, 5);
    assert_eq!(p.summary()?.revision, 10);
    assert!(!moved.join("media").exists());
    fs::rename(tmp.path().join("absent"), moved.join("media"))?;
    let cut = p.snapshot()?;
    assert_eq!(cut.clips[0].source_at(24)?, 12);
    assert_eq!(cut.mastering.gain_ratio, [3, 4]);
    assert_eq!(cut.grade.exposure_milli_ev, 500);
    let scene = p.take_scene(cut.selected("opening")?)?.unwrap();
    assert_eq!(scene.revision, 1);
    assert_eq!(p.scene("S")?.revision, 3);
    assert_eq!(fs::read(p.check_blob(&scene.blend)?)?, b"revision A");
    let original = p.scene_inputs(&scene)?;
    assert_eq!(
        fs::read(p.check_blob(&original["art"].blob)?)?,
        b"artwork A"
    );
    assert_eq!(
        fs::read(p.check_blob(&p.asset("art")?.blob)?)?,
        b"artwork B"
    );
    // The next ordinary write branches. Redo must not replay the other edit,
    // but a named bookmark remains available.
    p.apply(10, "branch", vec![Op::Select { id: "main".into() }])?;
    assert!(p.redo(11, "stale-redo").is_err());
    assert_eq!(
        p.snapshot_restore(11, "branch-restore", "second")?.root,
        next.root
    );
    for (i, d) in p.deltas(0, 32)?.iter().enumerate() {
        assert_eq!(d.committed.revision, i as u64 + 1);
    }
    Ok(())
}

#[test]
fn concurrent_replays_return_one_receipt() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let p = Project::open(dir.path())?;
    p.init(Timeline::default())?;
    let barrier = Barrier::new(2);
    std::thread::scope(|s| {
        let apply = || {
            barrier.wait();
            p.apply(
                0,
                "same",
                vec![Op::TimelineAdd {
                    id: "alt".into(),
                    copy_from: Some("main".into()),
                }],
            )
            .unwrap()
        };
        let other = s.spawn(apply);
        assert_eq!(apply(), other.join().unwrap());
    });
    assert_eq!(p.deltas(0, 10)?.len(), 1);
    Ok(())
}
