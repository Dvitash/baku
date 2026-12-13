//! Real build boundaries: full profile publication and failed late writers.
//! Run with tools/test-edit.sh (the normal workspace needs no native codec SDK).
use anyhow::Result;
use ba_edit::{Op, Project, Timeline};
use image::{Rgb, RgbImage};
use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
#[ignore = "requires the bundled FFmpeg SDK and ffprobe"]
fn profiles_and_publication_are_a_single_verified_generation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let p = Project::open(root.path())?;
    let doc: Timeline = serde_json::from_value(json!({
        "schema":"baku.edit/1","rate":[24,1],"canvas":[160,90],
        "profiles":["sdr","hdr10","phone","web"],
        "shots":{
            "lead":{"pick":"warm","takes":{"warm":{"available":[0,12],"source":{"kind":"solid","rgb":[188,94,13]}}}},
            "tail":{"pick":"card","takes":{"card":{"available":[-2,18],"source":{"kind":"card","title":"TAKE","ink":[255,250,245],"background":[18,32,64],"blink":[1,6]}}}}
        },
        "beats":[{"id":"join","sample":20000}],
        "clips":[{"id":"a","shot":"lead","at":[0,10]},
            {"id":"b","shot":"tail","at":[10,25],"beat":"join","transition":{"kind":"dissolve","left":2,"right":2}}]
    }))?;
    p.init(doc)?;
    let b = p.build(Some(0))?;
    let masters = root.path().join("masters");
    assert_eq!(b.movies.len(), 4);
    let mut first = None;
    for m in &b.movies {
        assert_eq!(m.qa.timing.keyframes, [0, 8, 12]);
        assert_eq!(m.qa.timing.priming, 1024);
        let out = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_packets",
                "-show_data_hash",
                "sha256",
                "-show_entries",
                "stream=duration_ts,time_base,start_pts:packet=data_hash",
                "-of",
                "json",
            ])
            .arg(masters.join(&b.generation).join(&m.file))
            .output()?;
        assert!(out.status.success());
        let probe: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(probe["streams"][0]["duration_ts"], 50_000);
        assert_eq!(probe["streams"][0]["time_base"], "1/48000");
        assert_eq!(probe["streams"][0]["start_pts"], 0);
        assert_eq!(
            first.get_or_insert_with(|| probe["packets"].clone()),
            &probe["packets"]
        );
    }
    let sheet = p.sheet(Some(0))?;
    assert_eq!(sheet.sheets.seams[0].frames, [8, 9, 10, 11, 12]);
    assert_eq!(sheet.sheets.contact.frames.len(), 16);
    assert!(sheet.directory.join("contact.png").is_file());
    let media = p.media_index(Some(0), 2)?;
    assert_eq!(media.timing.keyframes, [0, 8, 12]);
    assert!(media.peak_levels.len() > 1);
    assert_eq!(media.thumbnail_pages[0].frames[1], 2);
    p.verify(Some(0))?;
    // A truncated derivative must be rebuilt, independent verified GOPs retained.
    let broken = &b.movies[0].segments[1].recipe;
    fs::write(root.path().join(".baku-edit/objects").join(broken), [])?;
    let warm = p.build(None)?;
    assert!(!warm.aac_encoded && warm.remixed.is_empty());
    let repairs: Vec<_> = warm
        .movies
        .iter()
        .flat_map(|m| &m.segments)
        .filter(|s| s.encoded)
        .map(|s| s.at)
        .collect();
    assert_eq!(repairs, [[8, 12]]);
    let current = masters.join("current.json");
    let old = fs::read(&current)?;
    let proof = ba_frames::Frozen::new([160, 90], &"test", &"CPU")?;
    let add = serde_json::from_value(json!({"op":"take.add","shot":"lead","take":"scene",
        "media":{"available":[0,12],"source":{"kind":"scene","frozen":proof}}}))?;
    p.apply(
        0,
        "scene",
        vec![
            add,
            Op::Pick {
                shot: "lead".into(),
                take: "scene".into(),
            },
        ],
    )?;
    assert!(p.build(Some(1)).is_err());
    assert_eq!(fs::read(&current)?, old);
    let stale = p
        .build_with(Some(1), |_, run, dir| {
            p.apply(
                1,
                "switch-back",
                vec![Op::Pick {
                    shot: "lead".into(),
                    take: "warm".into(),
                }],
            )?;
            for &f in run {
                RgbImage::from_pixel(160, 90, Rgb([44, 62, 20])).save(ba_frames::path(dir, f))?;
            }
            Ok(())
        })
        .unwrap_err();
    assert!(stale.to_string().contains("REV_CONFLICT"), "{stale:?}");
    assert_eq!(fs::read(current)?, old);
    Ok(())
}

#[test]
#[ignore = "requires the bundled FFmpeg SDK"]
fn relocated_project_recovers_picture_sound_and_grade_by_content() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("original");
    fs::create_dir(&root)?;
    let p = Project::open(&root)?;
    p.init(Timeline {
        canvas: [96, 64],
        ..Default::default()
    })?;
    let mut wav = hound::WavWriter::create(
        root.join("sound.wav"),
        hound::WavSpec {
            channels: 1,
            sample_rate: 48000,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        },
    )?;
    for i in 0..48000 {
        wav.write_sample(if i == 1307 { 1_800_000i32 } else { 0 })?;
    }
    wav.finalize()?;
    RgbImage::from_pixel(96, 64, Rgb([80, 142, 56])).save(root.join("title.png"))?;
    p.apply(0,"setup",serde_json::from_value(json!([
        {"op":"media.set","id":"plate","kind":"title","path":"title.png"},
        {"op":"media.set","id":"voice","kind":"dialogue","path":"sound.wav"},
        {"op":"take.add","shot":"title","take":"a","media":{"source":{"kind":"image","media":"plate"},"available":[0,24]}},
        {"op":"clip.set","clip":{"id":"a","shot":"title","at":[0,24]}},
        {"op":"stem.set","stem":{"id":"line","media":"voice","role":"dialogue"}}
    ]))?)?;
    let first = p.build(Some(1))?;
    let movie = &first.movies[0];
    let saved_path = format!("masters/{}/{}", first.generation, movie.file);
    p.snapshot_save(1, "save", "reference")?;
    p.apply(
        2,
        "look",
        serde_json::from_value(json!([
            {"op":"grade.set","grade":{"exposure_milli_ev":1000}},
            {"op":"mastering.set","mastering":{"gain_ratio":[1,2]}},
            {"op":"media.set","id":"reference","kind":"video","path":saved_path}
        ]))?,
    )?;
    let idx = p.asset_index("reference")?;
    assert_eq!(idx.keyframes, [0]);
    assert_eq!(idx.duration_samples, Some(48000));
    assert_eq!(idx.hash, movie.blake3);
    assert!(!idx.thumbnail_pages.is_empty() && !idx.peak_levels.is_empty());
    let changed = p.build(Some(3))?;
    assert_eq!(
        changed.sound.meter.sample_peak,
        first.sound.meter.sample_peak * 0.5
    );
    assert_ne!(
        changed.movies[0].segments[0].payload,
        movie.segments[0].payload
    );
    assert_ne!(changed.sound.aac, first.sound.aac);
    assert!(changed.remixed.is_empty());
    fs::remove_file(root.join("title.png"))?;
    fs::remove_file(root.join("sound.wav"))?;
    fs::remove_dir_all(root.join(".baku-edit"))?;
    let relocated = dir.path().join("new");
    fs::rename(root, &relocated)?;
    let reopened = Project::open(relocated.join("project.json"))?;
    reopened.snapshot_restore(3, "restore", "reference")?;
    let restored = reopened.build(Some(4))?;
    assert_eq!(restored.root, first.root);
    assert_eq!(restored.movies[0].blake3, movie.blake3);
    assert_eq!(restored.sound.aac, first.sound.aac);
    Ok(())
}
