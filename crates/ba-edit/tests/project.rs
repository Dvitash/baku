//! Project revision authority: compare-and-swap, idempotency, crash recovery,
//! immutable notes, viewport cursors and the on-disk contract.
use ba_edit::{Item, Op, Project, Timeline};
use serde_json::{Value, json};
use std::fs;
use std::sync::{Arc, Barrier};
use std::thread;
use tempfile::TempDir;

fn fixture() -> Value {
    json!({"schema":"baku.edit/1","rate":[24,1],"canvas":[1920,1080],
        "shots":{"s":{"pick":"a","takes":{
            "a":{"available":[-2,60],"source":{"kind":"solid","rgb":[0,0,0]}},
            "b":{"available":[-2,60],"source":{"kind":"solid","rgb":[255,255,255]}}}}},
        "clips":[{"id":"c1","shot":"s","at":[0,24]},{"id":"c2","shot":"s","at":[24,48]}]})
}

fn timeline() -> Timeline {
    serde_json::from_value(fixture()).unwrap()
}

fn op(v: Value) -> Op {
    serde_json::from_value(v).unwrap()
}

fn pick(t: &str) -> Vec<Op> {
    vec![op(json!({"op":"take.pick","shot":"s","take":t}))]
}

fn doc(d: &TempDir) -> Vec<u8> {
    fs::read(d.path().join("project.json")).unwrap()
}

fn open() -> (TempDir, Project) {
    let d = tempfile::tempdir().unwrap();
    let p = Project::open(d.path()).unwrap();
    (d, p)
}

fn init() -> (TempDir, Project) {
    let (d, p) = open();
    p.init(timeline()).unwrap();
    (d, p)
}

fn chapter(f: u32) -> Vec<Op> {
    vec![op(
        json!({"op":"chapter.set","chapters":[{"id":"c","at":[0,24],"contract_frames":f}]}),
    )]
}

#[test]
fn competing_writers_commit_exactly_one_pick() {
    let (d, p) = init();
    let b = Arc::new(Barrier::new(4));
    let hs: Vec<_> = (0..4)
        .map(|i| {
            let (path, b) = (d.path().to_path_buf(), b.clone());
            thread::spawn(move || {
                let p = Project::open(path).unwrap();
                b.wait();
                p.apply(0, &format!("w{i}"), pick("b")).is_ok()
            })
        })
        .collect();
    let mut wins = 0;
    for h in hs {
        wins += h.join().unwrap() as usize;
    }
    assert_eq!(wins, 1);
    let t = p.snapshot().unwrap();
    assert_eq!((t.revision, t.shots["s"].pick.as_str()), (1, "b"));
}

#[test]
fn retry_replays_after_newer_revision_and_changed_payload_fails() {
    let (_dir, p) = init();
    assert_eq!(p.apply(0, "b", pick("b")).unwrap().revision, 1);
    assert_eq!(p.apply(1, "a", pick("a")).unwrap().revision, 2);
    assert_eq!(p.apply(0, "b", pick("b")).unwrap().revision, 1);
    let t = p.snapshot().unwrap();
    assert_eq!((t.revision, t.shots["s"].pick.as_str()), (2, "a"));
    let err = p.apply(0, "b", pick("a")).unwrap_err();
    assert!(err.to_string().contains("different request"));
    assert!(p.apply(0, "", pick("b")).is_err());
}

#[test]
fn invalid_batch_leaves_document_and_ordered_delta_log_untouched() {
    let (d, p) = init();
    let (before, log) = (doc(&d), d.path().join("history/revisions"));
    let count = fs::read_dir(&log).unwrap().count();
    let mut ops = pick("b");
    ops.push(op(json!({"op":"take.pick","shot":"s","take":"missing"})));
    let err = p.apply(0, "bad", ops).unwrap_err();
    assert!(err.to_string().contains("unknown take"));
    assert_eq!(doc(&d), before);
    assert_eq!(fs::read_dir(&log).unwrap().count(), count);
    assert_eq!(p.snapshot().unwrap().revision, 0);
    assert!(p.deltas(0, 8).unwrap().is_empty());
}

#[test]
fn recovery_finishes_installed_commit_without_operation_record() {
    let (d, p) = init();
    p.apply(0, "b", pick("b")).unwrap();
    p.apply(1, "a", pick("a")).unwrap();
    let s = d.path().join("history");
    fs::rename(s.join("revisions/2.json"), s.join("prepared.json")).unwrap();
    let replay = s
        .join("operations")
        .join(blake3::hash(b"a").to_hex().as_str());
    fs::remove_file(&replay).unwrap();
    let p = Project::open(d.path()).unwrap();
    let t = p.snapshot().unwrap();
    assert_eq!((t.revision, t.shots["s"].pick.as_str()), (2, "a"));
    assert!(!s.join("prepared.json").exists() && replay.exists());
    assert_eq!(p.deltas(0, 8).unwrap().len(), 2);
    assert_eq!(p.apply(1, "a", pick("a")).unwrap().revision, 2);
}

#[test]
fn notes_survive_a_pick_immutably() {
    let (_dir, p) = init();
    let n = op(json!({"op":"note.add","id":"n1","record_frame":10,"text":"keep"}));
    p.apply(0, "note", vec![n]).unwrap();
    let before = p.snapshot().unwrap().notes[0].clone();
    assert_eq!((before.rev, before.source_frame), (0, 10));
    p.apply(1, "b", pick("b")).unwrap();
    let t = p.snapshot().unwrap();
    assert_eq!(t.shots["s"].pick, "b");
    let note = serde_json::to_value(&t.notes[0]).unwrap();
    assert_eq!(serde_json::to_value(&before).unwrap(), note);
    let changes = serde_json::from_value(json!([
        {"op":"timeline.add","id":"branch","copy_from":"main"},
        {"op":"timeline.select","id":"branch"},
        {"op":"note.add","id":"n2","record_frame":3,"text":"branch"},
        {"op":"take.pick","shot":"s","take":"a"}
    ]))
    .unwrap();
    p.apply(2, "branch-note", changes).unwrap();
    let branch = p.snapshot().unwrap();
    assert_eq!(branch.notes[1].rev, 3);
    assert_eq!(
        branch.notes[1].take_hash,
        branch.selected("s").unwrap().digest().unwrap()
    );
    assert_eq!(p.timeline("main").unwrap().notes.len(), 1);
}

#[test]
fn edit_get_pages_by_range_and_rejects_a_stale_cursor() {
    let (_dir, p) = init();
    let first = p.edit_get(None, None, 1).unwrap();
    assert!(matches!(first.items[..], [Item::Clip { .. }]));
    let cursor = first.next.clone().unwrap();
    p.apply(0, "b", pick("b")).unwrap();
    let err = p.edit_get(None, Some(&cursor), 1).unwrap_err();
    assert!(err.to_string().contains("stale viewport cursor"));
    let page = p.edit_get(Some([24, 48]), None, 8).unwrap();
    assert!(matches!(&page.items[..], [Item::Clip { clip, .. }] if clip.id == "c2"));
    assert!(p.edit_get(Some([48, 24]), None, 8).is_err());
}

#[test]
fn manual_edits_and_the_contract_conflict() {
    let (d, p) = init();
    let mut t: ba_edit::Summary = serde_json::from_slice(&doc(&d)).unwrap();
    t.catalog.active = "manual change".into();
    let bytes = serde_json::to_vec_pretty(&t).unwrap();
    fs::write(d.path().join("project.json"), bytes).unwrap();
    let err = p.snapshot().unwrap_err();
    assert!(err.to_string().contains("outside revision"));
    assert!(p.apply(0, "b", pick("b")).is_err());
    let (_dir, p) = open();
    let mut t = timeline();
    let take = t.shots.get_mut("s").unwrap().takes.get_mut("a").unwrap();
    take.available = [0, 24];
    t.clips.truncate(1);
    t.clips[0].at = [0, 30];
    let err = p.init(t).unwrap_err();
    assert!(err.to_string().contains("insufficient handles"));
    p.init(timeline()).unwrap();
    assert!(p.apply(0, "bad", chapter(20)).is_err());
    assert_eq!(p.snapshot().unwrap().revision, 0);
    assert_eq!(p.apply(0, "ok", chapter(24)).unwrap().revision, 1);
}
