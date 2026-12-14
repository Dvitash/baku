//! P-EDIT: native, shrinkable properties. No wall-clock or speed assertions.
//! Slow native-codec, Blender and fsync cases have explicit trial counts;
//! PBT_MAX_RUNS, PBT_SEED and PBT_REPLAY use the usual Tear machinery.
#[path = "support/edit.rs"]
mod edit;
#[path = "../../crates/ba-commands/tests/support/sequence_inputs.rs"]
mod scene;
use ba_edit::{
    Clip, Effect, Grade, Item, Op, Project, Shot, Source, Take, Timeline, Transition, codec, meter,
    mix::{self, Doppler, Duck, MixState, Role, Stem},
    time::Rate,
};
use ba_frames::{Frozen, Store, verify};
use std::{collections::BTreeMap, fs, sync::Barrier};
use tear_pbt::prelude::*;

fn grade(n: i32) -> Op {
    Op::Grade {
        grade: Grade {
            exposure_milli_ev: n,
        },
    }
}

fn take(source: Source) -> Take {
    Take {
        available: [-16, 96],
        source,
        scene: None,
        scene_hash: None,
        events: vec![],
    }
}

/// P-EDIT-1. Full tagged journal round trip, arbitrary mutations, immutable
/// assets survive relocation, import hints cannot escape the project.
#[tear_pbt::test(profile = "pr")]
fn p_edit_1_portable_commits() {
    let cases = r#gen::tuple((
        r#gen::i32_range(-16..=95),
        r#gen::vec(r#gen::i32_range(-2000..=2000), 1..=4),
        r#gen::constant_from(vec![
            "../outside",
            "/outside",
            "..\\outside",
            "C:/outside",
            "//host/item",
        ]),
    ));
    property(cases, |cx, (frame, gains, bad)| {
        cx.collect(if frame < 0 {
            "negative source time"
        } else {
            "positive source time"
        });
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("old");
        fs::create_dir(&root).unwrap();
        let p = Project::open(&root).unwrap();
        p.init(Timeline::default()).unwrap();
        let mut frozen = Frozen::new([1920, 1080], &frame, &"cpu").unwrap();
        frozen
            .mapped
            .insert(frame, ba_frames::sha256(&frame.to_le_bytes()));
        let media = take(Source::Scene { frozen });
        let source = format!("sources/ref {frame} α.bin");
        fs::create_dir(root.join("sources")).unwrap();
        fs::write(root.join(&source), frame.to_be_bytes()).unwrap();
        let outside = tmp.path().join("outside");
        fs::write(&outside, b"real file outside the project").unwrap();
        let register = |name: &str| Op::Media {
            id: "ref".into(),
            path: name.into(),
            kind: ba_edit::MediaKind::Reference,
        };
        for path in [bad, "../outside", outside.to_str().unwrap()] {
            assert!(
                p.apply(0, "bad", vec![grade(25), register(path)]).is_err(),
                "P-EDIT-1: path {path}"
            );
            assert_eq!(p.summary().unwrap().revision, 0, "P-EDIT-1: partial batch");
        }
        p.apply(
            0,
            "first",
            vec![
                register(&source),
                Op::Add {
                    shot: "A".into(),
                    take: "orig".into(),
                    media: media.clone(),
                },
            ],
        )
        .unwrap();
        let mut revision = 1;
        for v in gains {
            let id = format!("grade-{revision}");
            let applied = p.apply(revision, &id, vec![grade(v)]).unwrap();
            assert_eq!(
                p.apply(revision, &id, vec![grade(v)]).unwrap(),
                applied,
                "P-EDIT-1: replay"
            );
            revision += 1;
            assert_eq!(applied.revision, revision, "P-EDIT-1: monotonicity");
            assert_eq!(
                p.snapshot().unwrap().grade.exposure_milli_ev,
                v,
                "P-EDIT-1: mutation"
            );
        }
        let moved = tmp.path().join("moved");
        fs::remove_file(root.join(source)).unwrap();
        fs::rename(root, &moved).unwrap();
        let p = Project::open(moved.join("project.json")).unwrap();
        assert_eq!(
            p.snapshot()
                .unwrap()
                .selected("A")
                .unwrap()
                .digest()
                .unwrap(),
            media.digest().unwrap(),
            "P-EDIT-1: mapped take"
        );
        let blob = p.asset("ref").unwrap().blob;
        assert_eq!(
            fs::read(p.check_blob(&blob).unwrap()).unwrap(),
            frame.to_be_bytes(),
            "P-EDIT-1: relocation"
        );
        assert_eq!(
            p.deltas(0, 32).unwrap().len() as u64,
            revision,
            "P-EDIT-1: recovery"
        );
    })
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-EDIT-1")
    .title("Tagged edits and media relocate by content")
    .example((-1, vec![-1350, 0, 925], "C:/outside"))
    .runs(8)
    .check();
}

/// P-EDIT-2. Competing revision-checked writers; restoring an older valid
/// head cannot make an already committed slot writable.
#[tear_pbt::test(profile = "pr")]
fn p_edit_2_revision_races() {
    property(
        r#gen::tuple((r#gen::usize_range(2..=5), r#gen::i32_range(-500..=500))),
        |cx, (n, ev)| {
            cx.collect(&format!("{n} writers"));
            let tmp = tempfile::tempdir().unwrap();
            let p = Project::open(tmp.path()).unwrap();
            p.init(Timeline::default()).unwrap();
            let doc = tmp.path().join("project.json");
            let old = fs::read(&doc).unwrap();
            let gate = Barrier::new(n);
            let wins = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..n)
                    .map(|i| {
                        let gate = &gate;
                        let p = p.clone();
                        scope.spawn(move || {
                            gate.wait();
                            p.apply(0, &format!("actor{i}"), vec![grade(ev + i as i32)])
                        })
                    })
                    .collect();
                threads
                    .into_iter()
                    .filter_map(|t| match t.join().unwrap() {
                        Ok(r) => Some(r),
                        Err(e) => {
                            assert!(e.to_string().contains("REV_CONFLICT"), "P-EDIT-2: {e:#}");
                            None
                        }
                    })
                    .collect::<Vec<_>>()
            });
            assert_eq!(wins.len(), 1, "P-EDIT-2: concurrent CAS");
            let journal = tmp.path().join("history/revisions/1.json");
            let committed = fs::read(&journal).unwrap();
            let second = p.snapshot_save(1, "bookmark", "first").unwrap();
            let third = p.apply(2, "next", vec![grade(950)]).unwrap();
            fs::write(&doc, &old).unwrap();
            assert!(
                p.apply(0, "lost", vec![grade(1000)]).is_err(),
                "P-EDIT-2: stale head"
            );
            assert_eq!(
                fs::read(&journal).unwrap(),
                committed,
                "P-EDIT-2: overwritten revision"
            );
            assert_eq!(
                p.deltas(0, 3)
                    .unwrap()
                    .into_iter()
                    .map(|d| d.committed)
                    .collect::<Vec<_>>(),
                [wins[0].clone(), second, third],
                "P-EDIT-2: lost change"
            );
        },
    )
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-EDIT-2")
    .title("One commit wins each revision and survives a stale head")
    .runs(8)
    .check();
}

fn idat(png: &mut Vec<u8>, data: &[u8]) {
    png.extend((data.len() as u32).to_be_bytes());
    let at = png.len();
    png.extend(b"IDAT");
    png.extend(data);
    png.extend(crc32fast::hash(&png[at..]).to_be_bytes());
}

/// P-EDIT-3. Reject truncation, CRC corruption, and corrupt inner zlib
/// trailers even if the caller recomputes a valid outer checksum.
#[tear_pbt::test(profile = "pr")]
fn p_edit_3_png_integrity() {
    property(
        r#gen::tuple((r#gen::u8_range(0..=255), r#gen::usize_range(0..=10000))),
        |cx, (id, pos)| {
            let proof = Frozen::new(edit::SIZE, &"bars", &"test").unwrap();
            let mut png = ba_imaging::encode_png_rgb8(&edit::bars(id)).unwrap();
            let clean = verify(&proof, 0, &png).unwrap();
            assert_eq!(&png[37..41], b"sRGB", "P-EDIT-3: untagged display PNG");
            let len = png.len();
            let cut = pos % len;
            cx.collect(if cut < len / 2 { "early" } else { "late" });
            assert!(
                verify(&proof, 0, &png[..cut]).is_err(),
                "P-EDIT-3: truncation {cut}"
            );
            let type_at = png.windows(4).position(|b| b == b"IDAT").unwrap();
            let end = type_at
                + 4
                + u32::from_be_bytes(png[type_at - 4..type_at].try_into().unwrap()) as usize;
            // The zlib header, compressed scanlines and Adler trailer may
            // all cross IDAT boundaries. The PNG framing is valid throughout.
            let payload = &png[type_at + 4..end];
            let split = pos % (payload.len() + 1);
            let mut chunked = png[..type_at - 4].to_vec();
            idat(&mut chunked, &payload[..split]);
            idat(&mut chunked, &payload[split..]);
            chunked.extend(&png[end + 4..]);
            assert_eq!(
                verify(&proof, 0, &chunked).unwrap().pixels,
                clean.pixels,
                "P-EDIT-3: split {split}"
            );
            let mut short = png[..type_at - 4].to_vec();
            idat(&mut short, &payload[..payload.len() - 1 - pos % 4]);
            short.extend(&png[end + 4..]);
            assert!(
                verify(&proof, 0, &short).is_err(),
                "P-EDIT-3: truncated Adler"
            );
            png[end - 1] ^= 1;
            assert!(verify(&proof, 0, &png).is_err(), "P-EDIT-3: PNG checksum");
            let crc = crc32fast::hash(&png[type_at..end]).to_be_bytes();
            png[end..end + 4].copy_from_slice(&crc);
            assert!(verify(&proof, 0, &png).is_err(), "P-EDIT-3: zlib checksum");
        },
    )
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-EDIT-3")
    .title("Only complete and internally valid PNG datastreams are receipts")
    .example((129, 1))
    .check();
}

/// P-EDIT-4. Distinct renderer versions and dependency mutations never
/// inherit stale pixels. Compare actual numbered raster bytes against cold.
#[tear_pbt::test(profile = "pr")]
fn p_edit_4_frame_closure() {
    let cases = r#gen::tuple((
        r#gen::u8_range(0..=127),
        r#gen::i32_range(-9..=9),
        r#gen::i32_range(1..=4),
    ));
    property(cases, |cx, (version, first, step)| {
        cx.collect(&format!("step {step}"));
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let times: Vec<_> = (0..4).map(|i| first + i * step).collect();
        let mut proof = Frozen::new(edit::SIZE, &"scene", &("baku", version)).unwrap();
        let mut expected = [0u8, 1, 2, 3];
        for phase in 0..4 {
            if phase == 1 {
                proof.mapped.insert(times[1], "plate changed".into());
                expected[1] += 64;
            } else if phase == 2 {
                proof.renderer = Frozen::new(edit::SIZE, &"scene", &("baku", version + 1))
                    .unwrap()
                    .renderer;
                for n in &mut expected {
                    *n += 8;
                }
            }
            let (manifest, report) = store
                .resolve(&proof, &times, step, 4, None, |run, dir| {
                    for &f in run {
                        let idx = ((f - first) / step) as usize;
                        edit::bars(expected[idx]).save(ba_frames::path(dir, f))?;
                    }
                    Ok(())
                })
                .unwrap();
            assert_eq!(
                report.rendered,
                [4, 1, 4, 0][phase],
                "P-EDIT-4: stale recipe"
            );
            for (receipt, id) in manifest.frames.iter().zip(expected) {
                let actual = image::open(store.blob(receipt).unwrap()).unwrap().to_rgb8();
                assert_eq!(
                    actual.as_raw(),
                    edit::bars(id).as_raw(),
                    "P-EDIT-4: stale raster"
                );
            }
        }
    })
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-EDIT-4")
    .title("Frame influence and build version carry through to stored pixels")
    .runs(6)
    .check();
}

/// P-EDIT-5. Drive actual Blender through its Rust RNA and handler APIs.
/// The fresh-store oracle cannot share a stale receipt with the warm path.
#[tear_pbt::test(profile = "pr")]
fn p_edit_5_actual_scene_influence() {
    scene::isolated(|eng| {
        // The process can only be stamped once. Generated build versions
        // exercise the store in P-EDIT-4; check the real adapter here.
        scene::build_change(eng);
        property(
            r#gen::tuple((
                r#gen::u32_range(65..=145),
                r#gen::u32_range(65..=120),
                r#gen::u32_range(83..=120),
                r#gen::i32_range(2..=6),
            )),
            |_, (axis, bounds, quad, end)| {
                scene::constraint(eng, f64::from(axis) / 100.);
                scene::driver(eng, f64::from(bounds) / 100.);
                scene::attribute(eng, end);
                scene::geometry(eng, f64::from(quad) / 100.);
            },
        )
        .suppress_health_check(HealthCheck::TooSlow)
        .property_id("P-EDIT-5")
        .title("Cycles constraints, drivers, View Layer attributes and imports equal fresh pixels")
        .runs(3)
        .example((130, 120, 100, 3))
        .check();
    });
}

/// P-EDIT-6. The key is the audible, resampled dialogue before fader
/// processing. Inspect distinct channels, including arbitrary block splits.
#[tear_pbt::test(profile = "pr")]
fn p_edit_6_doppler_duck() {
    property(
        r#gen::tuple((
            r#gen::u32_range(5..=100),
            r#gen::usize_range(500..=1800),
            r#gen::u32_range(2..=18),
            r#gen::usize_range(1..=8191),
        )),
        |cx, (speed, onset, depth, split)| {
            cx.collect(if split < onset {
                "split before"
            } else {
                "split during/after"
            });
            let voice = Stem {
                id: "voice".into(),
                samples: 8192,
                // Even the loudest post-fader sample is below the detector.
                gain_ratio: [1, 8],
                doppler: Some(Doppler {
                    apex: 4096,
                    speed: speed as f32,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let bed = Stem {
                id: "bed".into(),
                role: Role::Music,
                samples: 8192,
                duck: Some(Duck {
                    key: "voice".into(),
                    attack: 0,
                    release: 0,
                    depth_db: depth as f32,
                    threshold_db: -20.,
                }),
                ..Default::default()
            };
            let src = (0..8192)
                .flat_map(|i| {
                    [
                        if (onset..onset + 400).contains(&i) {
                            0.5
                        } else {
                            0.
                        },
                        0.,
                    ]
                })
                .collect();
            let media = BTreeMap::from([
                ("voice".into(), src),
                ("bed".into(), [0., 0.5].repeat(8192)),
            ]);
            let mut state = MixState::default();
            let stems = [voice, bed];
            let mut pcm = mix::mix_block(&stems, &media, 0, split, &mut state)
                .unwrap()
                .pcm;
            pcm.extend(
                mix::mix_block(&stems, &media, split as u64, 8192 - split, &mut state)
                    .unwrap()
                    .pcm,
            );
            let frames = pcm.as_chunks::<2>().0;
            // Independent forward propagation instead of the mixer's
            // inverse map. The -20 dB detector crosses the interpolated
            // edges at 20% of the 0.5 plateau, before gain is applied.
            let arrival = |emit: f64| {
                let x = (emit - 4096.) * f64::from(speed) / 48000.;
                emit + (x.hypot(1.) - 1.) * 48000. / 343.
            };
            let start = arrival(onset as f64 - 0.8);
            let end = arrival(onset as f64 + 399.8);
            for (i, &[v, m]) in frames.iter().enumerate() {
                let hot = start < i as f64 && (i as f64) < end;
                assert_eq!(v > 0.1 / 8., hot, "P-EDIT-6: voice at {i}");
                let expected = if hot {
                    0.5 * 10f32.powf(-(depth as f32) / 20.)
                } else {
                    0.5
                };
                assert!(
                    (m - expected).abs() < 1e-5,
                    "P-EDIT-6: wrong envelope at {i}"
                );
            }
        },
    )
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-EDIT-6")
    .title("Doppler movement and the pre-gain detector remain sample-aligned")
    .check();
}

/// P-EDIT-7. Presentation-end true peak must equal the same crest in the
/// interior, without including detector padding in the reported sample count.
#[tear_pbt::test(profile = "pr")]
fn p_edit_7_final_crest() {
    property(
        r#gen::tuple((r#gen::usize_range(256..=5000), r#gen::u32_range(5..=98))),
        |_, (n, percent)| {
            let a = percent as f32 / 100.;
            let mut pcm = vec![0f32; 2 * (n - 4)];
            pcm.extend([-a, a, a, -a].into_iter().flat_map(|s| [s, s]));
            let m = meter::measure(&pcm).unwrap();
            pcm.extend([0.; 128]);
            let padded = meter::measure(&pcm).unwrap();
            assert_eq!(m.frames, n, "P-EDIT-7: detector padding escaped");
            assert_eq!(
                m.true_peak_dbtp, padded.true_peak_dbtp,
                "P-EDIT-7: missed FIR tail"
            );
            assert!(
                m.true_peak_dbtp.unwrap() > 20. * f64::from(a).log10(),
                "P-EDIT-7: missed intersample peak"
            );
        },
    )
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-EDIT-7")
    .title("Crest at the last sample is metered before publication")
    .check();
}

/// P-EDIT-8. A measured lag is signed and exact, never a vacuous search
/// over only the unshifted copy.
#[tear_pbt::test(profile = "pr")]
fn p_edit_8_short_lag() {
    property(
        r#gen::tuple((
            r#gen::usize_range(512..=4096),
            r#gen::i32_range(-40..=40),
            r#gen::u32_range(6..=45),
        )),
        |cx, (len, lag, width)| {
            cx.collect(if lag < 0 { "early" } else { "late/on time" });
            let signal = |shift: i32| -> Vec<f32> {
                (0..len)
                    .flat_map(|i| {
                        let x = (i as i32 - len as i32 / 2 - shift) as f32 / width as f32;
                        [0.1 * (-x * x).exp(); 2]
                    })
                    .collect()
            };
            let result = meter::alignment(&signal(0), &signal(lag)).unwrap();
            assert!(
                result.iter().any(|w| w.lag_samples == Some(lag))
                    && result
                        .iter()
                        .all(|w| w.lag_samples.is_none_or(|x| x == lag)),
                "P-EDIT-8: {result:?}, want {lag}"
            );
        },
    )
    .example((2000, 4, 45))
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-EDIT-8")
    .title("Short pulse offsets in identical-length buffers")
    .check();
}

/// P-EDIT-9. Independent interval intersection oracle, paged one item at a time.
#[tear_pbt::test(profile = "pr")]
fn p_edit_9_dissolve_coverage() {
    let cases = r#gen::tuple((
        r#gen::u32_range(1..=10),
        r#gen::u32_range(1..=10),
        r#gen::u32_range(0..=39),
        r#gen::u32_range(1..=9),
    ));
    property(cases, |_, (left, right, a, len)| {
        let b = (a + len).min(40);
        let mut t = Timeline::default();
        for (i, id) in ["a", "b"].into_iter().enumerate() {
            let rgb = [255 * i as u8; 3];
            t.shots.insert(
                id.into(),
                Shot {
                    pick: "v".into(),
                    takes: BTreeMap::from([("v".into(), take(Source::Solid { rgb }))]),
                },
            );
            t.clips.push(Clip {
                id: id.into(),
                shot: id.into(),
                at: [i as u32 * 20, (i as u32 + 1) * 20],
                ..Default::default()
            });
        }
        t.clips[1].transition = Some(Transition {
            kind: Effect::Dissolve,
            left,
            right,
        });
        t.validate().unwrap();
        let mut cursor = None;
        let mut ids = Vec::new();
        loop {
            let w = t.window(Some([a, b]), None, cursor.as_deref(), 1).unwrap();
            for item in w.items {
                if let Item::Clip { clip, .. } = item {
                    ids.push(clip.id);
                }
            }
            assert!(ids.len() <= 2, "P-EDIT-9: duplicate cursor page");
            cursor = w.next;
            if cursor.is_none() {
                break;
            }
        }
        let mut expected = vec![];
        if a < 20 + right {
            expected.push("a");
        }
        if b > 20 - left {
            expected.push("b");
        }
        assert_eq!(ids, expected, "P-EDIT-9: [{a},{b})");
    })
    .example((2, 2, 19, 1))
    .example((2, 2, 20, 1))
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-EDIT-9")
    .title("Window includes both transition handles exactly once")
    .check();
}

/// P-EDIT-10. Measure the actual MP4 edit duration, not the decoder's
/// padded sample count or a sum of independently rounded GOP lengths.
#[tear_pbt::test(profile = "pr")]
fn p_edit_10_aac_at_rational_endpoints() {
    let rates = r#gen::tuple((
        r#gen::u32_range(20..=60),
        r#gen::u32_range(1..=1001),
        r#gen::u32_range(0..=1000),
        r#gen::usize_range(1..=21),
        r#gen::bool(),
    ))
    .map(|(base, q, rem, n, hdr)| (base * q + rem % q, q, n, hdr));
    property(rates, |cx, (num, den, n, hdr)| {
        let rate = Rate::new(num, den).unwrap();
        let count = edit::samples(n, num, den);
        cx.collect(if count.is_multiple_of(48) {
            "millisecond"
        } else {
            "submillisecond"
        });
        assert_eq!(
            rate.sample(n as i64).unwrap() as usize,
            count,
            "P-EDIT-10: sample clock"
        );
        let v = codec::Video {
            size: edit::SIZE,
            rate,
            hdr,
            crf: 18,
        };
        let ids: Vec<_> = (1..=n as u8).collect();
        let gops: Vec<_> = ids
            .chunks((n / 2).max(1))
            .map(|part| codec::picture(v, part.len(), |i| Ok(edit::bars(part[i]))).unwrap())
            .collect();
        let impulse = count / 2;
        let mut signal = vec![0.; count * 2];
        signal[impulse * 2..impulse * 2 + 2].copy_from_slice(&[0.65, 0.3]);
        let audio = codec::audio(&signal).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("clock.mp4");
        codec::mux(&path, v, &gops, &audio, count as i64).unwrap();
        let decoded = edit::check_movie("P-EDIT-10", &path, v, &ids);
        let (peak, _) = decoded
            .as_chunks::<2>()
            .0
            .iter()
            .enumerate()
            .max_by(|a, b| a.1[0].abs().total_cmp(&b.1[0].abs()))
            .unwrap();
        assert_eq!(peak, impulse, "P-EDIT-10: decoded AAC priming");
    })
    .example((24, 1, 5, false))
    .example((24, 1, 10, true))
    .example((375, 8, 9, false)) // 1024 samples per frame, no trailing padding.
    .example((24000, 1001, 13, false))
    .example((30000, 1001, 7, true))
    .example((60000, 1001, 13, false))
    .example((60000, 1001, 1, true)) // Shorter than one AAC access unit.
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-EDIT-10")
    .title("Independent sample-table and decoded frame ID checks at rational rates")
    .runs(24)
    .check();
}

/// P-EDIT-11. Swap two equal-length cache indexes. File size, asset role
/// and name are insufficient proof of the source of waveform data.
#[tear_pbt::test(profile = "pr")]
fn p_edit_11_index_identity() {
    property(
        r#gen::tuple((r#gen::u32_range(5..=30), r#gen::u32_range(40..=80))),
        |_, (quiet, loud)| {
            let dir = tempfile::tempdir().unwrap();
            let p = Project::open(dir.path()).unwrap();
            p.init(Timeline::default()).unwrap();
            let ops = [("a", quiet), ("b", loud)]
                .into_iter()
                .map(|(id, level)| {
                    edit::wave(&dir.path().join(id), level as f32 / 100., 2048);
                    Op::Media {
                        id: id.into(),
                        kind: ba_edit::MediaKind::Dialogue,
                        path: id.into(),
                    }
                })
                .collect();
            p.apply(0, "add", ops).unwrap();
            let a = p.asset_index("a").unwrap();
            let b = p.asset_index("b").unwrap();
            let path =
                |page: &ba_edit::AssetIndex| dir.path().join(&page.directory).join("index.json");
            fs::copy(path(&b), path(&a)).unwrap();
            assert_eq!(
                p.asset_index("a").unwrap().peak_levels,
                a.peak_levels,
                "P-EDIT-11: substituted peak data"
            );
        },
    )
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-EDIT-11")
    .title("Waveform evidence belongs to the requested bytes")
    .runs(6)
    .check();
}

/// P-EDIT-12. Reference sampler works in zero-based picture ordinals.
/// Weighted endpoint sums stay nonnegative even on negative source frames,
/// so ordinary integer division is independent of Clip's signed floor map.
#[tear_pbt::test(profile = "pr")]
fn p_edit_12_source_picture_events() {
    use ba_edit::{ResolvedEvent, SourceEvent};
    let piece = r#gen::tuple((r#gen::i32_range(1..=9), r#gen::i32_range(0..=11)));
    let cases = r#gen::tuple((
        r#gen::i32_range(-4000..=4000),
        r#gen::i32_range(0..=11),
        r#gen::i32_range(-4800..=4800),
        r#gen::u32_range(1..=12),
        r#gen::vec(piece, 1..=7),
        r#gen::constant_from(vec![
            (24, 1),
            (24000, 1001),
            (30000, 1001),
            (60000, 1001),
            (256, 5),
        ]),
    ));
    property(
        cases,
        |cx, (origin, picture, offset, lead, pieces, (num, den))| {
            let source_frame = origin + picture;
            let mut media = take(Source::Solid { rgb: [8, 16, 32] });
            media.available = [origin, origin + 12];
            media.events = vec![SourceEvent {
                id: "impact".into(),
                kind: "contact".into(),
                source_frame,
                sub_frame_ppm: 250_000,
                sample_offset: offset,
                ..Default::default()
            }];
            let mut t = Timeline {
                rate: Rate::new(num, den).unwrap(),
                ..Default::default()
            };
            t.shots.insert(
                "s".into(),
                Shot {
                    pick: "a".into(),
                    takes: BTreeMap::from([("a".into(), media)]),
                },
            );
            let mut pictures: Vec<_> = (0..lead as i32).collect();
            let mut x = 1;
            let mut ramp = vec![[0, origin + x]];
            for (n, y) in pieces {
                pictures.extend((0..n).map(|k| (x * (n - k) + y * k) / n));
                ramp.push([pictures.len() as i32 - lead as i32, origin + y]);
                x = y;
            }
            t.clips = vec![
                Clip {
                    id: "head".into(),
                    shot: "s".into(),
                    at: [0, lead],
                    source_in: origin,
                    ..Default::default()
                },
                Clip {
                    id: "again".into(),
                    shot: "s".into(),
                    at: [lead, pictures.len() as u32],
                    source_in: origin + 1,
                    ramp,
                    ..Default::default()
                },
            ];
            let mut all = Vec::new();
            for c in &t.clips {
                let frames: Vec<_> = (c.at[0]..c.at[1])
                    .filter(|&f| pictures[f as usize] == picture)
                    .collect();
                assert_eq!(
                    c.record_frames_for(source_frame).unwrap(),
                    frames,
                    "P-EDIT-12: picture {picture}"
                );
                let events: Vec<_> = frames
                    .into_iter()
                    .map(|f| ResolvedEvent {
                        clip_id: c.id.clone(),
                        event_id: "impact".into(),
                        kind: "contact".into(),
                        source_frame,
                        record_frame: f,
                        sample: edit::samples(f as usize, num, den) as i64 + i64::from(offset),
                    })
                    .collect();
                assert_eq!(
                    t.resolve_events(Some(&c.id)).unwrap(),
                    events,
                    "P-EDIT-12: clip {}",
                    c.id
                );
                all.extend(events);
            }
            cx.collect(match all.len() {
                0 => "skipped",
                1 => "once",
                _ => "repeated",
            });
            assert_eq!(
                t.resolve_events(None).unwrap(),
                all,
                "P-EDIT-12: record order"
            );
        },
    )
    .suppress_health_check(HealthCheck::TooSlow)
    .property_id("P-EDIT-12")
    .title("Every use of a native picture yields its exact signed 48 kHz event")
    .example((3086, 1, 500, 3, vec![(4, 1), (3, 6), (5, 0)], (30000, 1001)))
    .example((-10, 0, -257, 1, vec![(4, 0), (2, 0), (2, 9)], (256, 5)))
    .example((1, 4, 0, 2, vec![(1, 9), (1, 2)], (24, 1)))
    .check();
}
