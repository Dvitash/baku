//! Tier-1 A1/A4/A5 assembly proof: literal 1088f@24 cut sheet, 68-beat grid,
//! piecewise retime, dissolve handles, aligned 128f dirty spans and NTSC clocks.
use anyhow::{Result, ensure};
use ba_edit::time::{Rate, SAMPLE_RATE, beat_grid};
use ba_edit::{Clip, Effect, Shot, Source, Take, Timeline, Transition};
use std::collections::BTreeMap;

const CUTS: [u32; 17] = [
    0, 80, 160, 256, 320, 368, 448, 576, 640, 704, 752, 800, 848, 896, 1008, 1024, 1088,
];

fn take(available: [i32; 2]) -> Take {
    Take {
        scene: None,
        scene_hash: None,
        events: vec![],
        available,
        source: Source::Solid { rgb: [24, 32, 48] },
    }
}

fn shot(pick: &str, t: Take) -> Shot {
    Shot {
        pick: pick.into(),
        takes: BTreeMap::from([(pick.into(), t)]),
    }
}

fn clip(i: usize, shot: &str, at: [u32; 2]) -> Clip {
    Clip {
        id: format!("v1.{i}"),
        shot: shot.into(),
        at,
        ..Clip::default()
    }
}

fn base() -> Result<Timeline> {
    let slate = Take {
        scene: None,
        scene_hash: None,
        events: vec![],
        available: [-12, 1100],
        source: Source::Card {
            title: "LAUNCH V6".into(),
            ink: [240; 3],
            background: [8; 3],
            blink: None,
        },
    };
    let mut clips: Vec<Clip> = (0..16)
        .map(|i| {
            clip(
                i,
                if i == 0 { "slate" } else { "capture" },
                [CUTS[i], CUTS[i + 1]],
            )
        })
        .collect();
    clips[1].transition = Some(Transition {
        kind: Effect::Dissolve,
        left: 4,
        right: 4,
    });
    clips[5].beat = Some("b6.4".into());
    let shots: BTreeMap<String, Shot> = BTreeMap::from([
        ("slate".into(), shot("card", slate)),
        ("capture".into(), shot("hot", take([-12, 1100]))),
    ]);
    Ok(Timeline {
        beats: beat_grid(0, [90, 1], 4, 68)?,
        shots,
        clips,
        ..Default::default()
    })
}

fn retime(knots: Vec<[i32; 2]>, source_in: i32) -> Result<Timeline> {
    let ramped = Clip {
        id: "ramp".into(),
        shot: "r".into(),
        at: [0, 48],
        source_in,
        ramp: knots,
        ..Clip::default()
    };
    let tl = Timeline {
        shots: BTreeMap::from([("r".into(), shot("hot", take([-12, 120])))]),
        clips: vec![ramped],
        ..Default::default()
    };
    tl.validate()?;
    Ok(tl)
}

fn oracle(frame: i64, [num, den]: [u32; 2]) -> i64 {
    let n = frame as i128 * SAMPLE_RATE as i128 * den as i128;
    let d = num as i128;
    let (q, r) = (n / d, n % d);
    i64::try_from(if 2 * r >= d { q + 1 } else { q }).unwrap()
}

pub fn check() -> Result<serde_json::Value> {
    let tl = base()?;
    tl.validate()?;
    ensure!(
        tl.end() == 1088 && tl.samples()? == 2_176_000,
        "clock drift"
    );
    for (i, w) in CUTS.windows(2).enumerate() {
        ensure!(tl.clips[i].at == [w[0], w[1]], "literal cut {i} drift");
        ensure!(w[0] % 16 == 0, "unmarked gap at {}", w[0]);
    }
    for f in 0..1088 {
        let owners = tl
            .clips
            .iter()
            .filter(|c| c.at[0] <= f && f < c.at[1])
            .count();
        ensure!(owners == 1, "frame {f} has {owners} owners");
    }
    for (i, b) in tl.beats.iter().enumerate() {
        ensure!(
            b.sample == i as i64 * 32_000 && b.sample / 2000 == i as i64 * 16,
            "beat drift"
        );
        ensure!(tl.rate.residual(b.sample)? == 0, "beat {} off grid", b.id);
        ensure!(
            b.down == (i % 4 == 0) && b.bar as usize == i / 4 + 1,
            "bar map {}",
            b.id
        );
    }
    ensure!(tl.beats.len() == 68 && tl.beats[67].bar == 17, "beat count");
    let wide = tl.selected("capture")?.available;
    ensure!(
        wide == [-12, 1100] && -wide[0] == 12 && wide[1] - 1088 == 12,
        "12f handles"
    );

    let spans = tl.spans()?;
    let joins: Vec<_> = spans.iter().filter(|s| s.join).collect();
    ensure!(
        joins.len() == 1 && joins[0].at == [76, 84] && joins[0].clip == 1,
        "dissolve span"
    );
    ensure!(tl.end() == 1088, "transition added frames");
    ensure!(
        spans
            .iter()
            .all(|s| s.at[0] < s.at[1] && s.at[1] - s.at[0] <= 48),
        "span width"
    );
    ensure!(spans.iter().filter(|s| s.clip == 0).map(|s| s.at[1]).max() == Some(76));
    ensure!(
        spans
            .iter()
            .filter(|s| s.clip == 1 && !s.join)
            .all(|s| s.at[0] >= 84)
    );

    let mut short = tl.clone();
    short
        .shots
        .get_mut("capture")
        .unwrap()
        .takes
        .insert("hot".into(), take([0, 80]));
    ensure!(
        short
            .validate()
            .unwrap_err()
            .to_string()
            .contains("insufficient handles"),
        "short handles accepted"
    );
    let mut gap = tl.clone();
    gap.clips[7].at[1] += 1;
    ensure!(gap.validate().is_err(), "one-frame boundary shift accepted");
    let mut stale = tl.clone();
    stale.beats[23].sample += 2000;
    ensure!(stale.validate().is_err(), "one-frame beat shift accepted");

    let ramp = retime(vec![[0, 12], [16, 20], [32, 36], [48, 60]], 12)?;
    for t in 0..48u32 {
        let want = if t < 16 {
            12 + i64::from(t) / 2
        } else if t < 32 {
            20 + i64::from(t - 16)
        } else {
            36 + 3 * i64::from(t - 32) / 2
        };
        ensure!(
            i64::from(ramp.clips[0].source_at(t)?) == want,
            "ramp tick {t}"
        );
    }
    let back = retime(vec![[0, 40], [12, 40], [28, 20], [48, 10]], 40)?;
    let mut sum = 0i64;
    let mut prev = i64::from(back.clips[0].source_at(0)?);
    for t in 1..48u32 {
        let s = i64::from(back.clips[0].source_at(t)?);
        ensure!(s <= prev && (t > 12 || s == 40), "hold/reverse tick {t}");
        sum += s - prev;
        prev = s;
    }
    ensure!(prev == 10 && sum == -30, "speed integral");

    let mut a4 = Timeline::default();
    a4.shots
        .insert("cap".into(), shot("hot", take([-12, 1200])));
    a4.clips = [(0, 576), (576, 704), (704, 1168)]
        .iter()
        .enumerate()
        .map(|(i, &(a, b))| clip(i, "cap", [a, b]))
        .collect();
    let a4spans = a4.spans()?;
    let piece: Vec<[u32; 2]> = a4spans
        .iter()
        .filter(|s| s.clip == 1)
        .map(|s| s.at)
        .collect();
    ensure!(piece == [[576, 624], [624, 672], [672, 704]], "A4 spans");
    ensure!(
        a4spans
            .iter()
            .filter(|s| s.clip != 1)
            .all(|s| s.at[1] <= 576 || s.at[0] >= 704),
        "unrelated span"
    );
    ensure!(
        a4spans.iter().all(|s| !s.join && s.at[1] - s.at[0] <= 48),
        "A4 span edges"
    );
    ensure!(
        a4.end() == 1168 && a4.end() - 128 == 1040,
        "A4 preserved frames"
    );

    let mut checked = 0u32;
    for r in [[24000, 1001], [30000, 1001]] {
        let rate = Rate::new(r[0], r[1])?;
        for f in 0..=2400i64 {
            ensure!(rate.sample(f)? == oracle(f, r), "ntsc {r:?} frame {f}");
            ensure!(
                rate.nearest_frame(oracle(f, r))? == f,
                "ntsc inverse {r:?} {f}"
            );
            checked += 1;
        }
    }
    ensure!(
        Rate::new(30000, 1001)?.sample(5)? == 8008,
        "five NTSC frames"
    );
    ensure!(
        Rate::new(24000, 1001)?.sample(24)? == 48_048,
        "24 NTSC frames"
    );
    ensure!(
        tl.rate.nearest_frame(60_043)? == 30 && tl.rate.residual(60_043)? == -43,
        "residual"
    );
    let step = (SAMPLE_RATE as i64 * 1001 + 15_000) / 30_000;
    ensure!(
        step == 1602 && 5 * step != oracle(5, [30000, 1001]),
        "constant-rate drift"
    );

    Ok(serde_json::json!({
        "bench": "edit-fast/1", "task": "assembly",
        "frames": 1088, "samples": 2_176_000u32, "cuts": 16,
        "beats": {"count": 68, "bars": 17, "spacing": 32_000, "residual": 0},
        "handles": {"available": [-12, 1100], "each": 12},
        "drift": 0, "owners": "one",
        "ramp": {"frames": 48, "knots": 4, "last": 58, "reverse_integral": -30},
        "transition": {"span": [76, 84], "left": 4, "right": 4, "added": 0},
        "a4": {"end": 1168, "spans": piece, "preserved": 1040},
        "ntsc": {"checked": checked, "five_frames": 8008},
        "rejected": ["cut+1f", "beat+1f", "missing_handles", "constant_frame_step"],
    }))
}
