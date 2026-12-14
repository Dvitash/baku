//! Separate latency study: twenty fresh projects so the changed GOP/AAC are
//! always first-time encodes. Apply, sync, remux, full decode and publication
//! are inside the warm timers; the initial build is not.
use anyhow::{Result, ensure};
use ba_edit::{Op, Project, Timeline};
use serde_json::{Value, json};
use std::time::Instant;

fn sample(i: u8) -> Result<[f64; 3]> {
    let dir = tempfile::tempdir()?;
    let mut wav = hound::WavWriter::create(
        dir.path().join("pass.wav"),
        hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )?;
    for n in 0..24_000 {
        let x = std::f32::consts::TAU * (625. + f32::from(i)) * n as f32 / 48_000.;
        wav.write_sample((x.sin() * 5200.) as i16)?;
    }
    wav.finalize()?;
    let t: Timeline = serde_json::from_value(json!({
        "schema":"baku.edit/1","rate":[24,1],"canvas":[1280,720],
        "shots":{
            "slug":{"pick":"a","takes":{"a":{"available":[0,12],"source":{"kind":"solid","rgb":[2,4,6]}}}},
            "insert":{"pick":"base","takes":{
                "base":{"available":[0,24],"source":{"kind":"card","title":"BAKU","ink":[243,230,166],"background":[40,88,110],"blink":[10,16]}},
                "alt":{"available":[0,24],"source":{"kind":"card","title":"ALTERNATE","ink":[225,232,234],"background":[61,98,125],"blink":[11,17]}}}}
        },
        "clips":[{"id":"a","shot":"slug","at":[0,12]},{"id":"b","shot":"insert","at":[12,36]},{"id":"c","shot":"slug","at":[36,48]}],
        "stems":[{"id":"pass","source":"pass.wav","at":24000,"role":"sfx","samples":24000,"fade_in":500,"fade_out":500}]
    }))?;
    let p = Project::open(dir.path())?;
    p.init(t)?;
    let cold = Instant::now();
    p.build(None)?;
    let cold_ms = cold.elapsed().as_secs_f64() * 1000.;
    let audio = Instant::now();
    p.apply(
        0,
        "audio",
        vec![Op::Gain {
            stem: "pass".into(),
            gain_ratio: [6, 5],
        }],
    )?;
    let mix = p.build(Some(1))?;
    let audio_ms = audio.elapsed().as_secs_f64() * 1000.;
    ensure!(
        mix.remixed == [[24_000, 48_000]]
            && mix.aac_encoded
            && mix.movies[0].segments.iter().all(|s| !s.encoded),
        "audio locality"
    );
    let pic = Instant::now();
    p.apply(
        1,
        "picture",
        vec![Op::Pick {
            shot: "insert".into(),
            take: "alt".into(),
        }],
    )?;
    let next = p.build(Some(2))?;
    let picture_ms = pic.elapsed().as_secs_f64() * 1000.;
    ensure!(
        next.remixed.is_empty()
            && !next.aac_encoded
            && next.movies[0]
                .segments
                .iter()
                .filter(|s| s.encoded)
                .map(|s| s.at)
                .eq([[12, 36]]),
        "picture locality"
    );
    Ok([cold_ms, audio_ms, picture_ms])
}

pub fn run() -> Result<Value> {
    let mut times = [Vec::new(), Vec::new(), Vec::new()];
    let mut raw = Vec::new();
    for i in 0..20 {
        let row = sample(i)?;
        for (col, v) in times.iter_mut().zip(row) {
            col.push(v);
        }
        raw.push(row);
    }
    let [cold, audio, picture] = times.map(|mut col| {
        col.sort_by(f64::total_cmp);
        [col[9], col[18]]
    });
    let passed = audio[1] < 1000. && picture[1] < 2000.;
    Ok(
        json!({"schema":"edit-latency/1","passed":passed,"runs":20,"size":[1280,720],"frames":48,
        "p50_p95_ms":{"cold":cold,"audio":audio,"picture":picture},"raw_ms":raw}),
    )
}
