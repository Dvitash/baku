//! Sample-exact stereo 48 kHz block mixer: gain/automation -> fades -> voice-keyed duck ->
//! constant-power pan -> sum. Carrying [`MixState`] makes block splits bit-identical; inactive
//! stems drop their state, so block keys need only [`active`] stems. No limiter or IO.
use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
pub const SAMPLE_RATE: u32 = 48_000;
const SR: f64 = SAMPLE_RATE as f64;
const SNAP: f64 = 1e-9;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    Dialogue,
    Music,
    Sfx,
    Ambience,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Stem {
    pub id: String,
    pub role: Role,
    pub source: String,
    pub media: Option<String>,
    pub sha256: String,
    pub at: i64,
    pub source_in: u64,
    pub samples: u64,
    pub gain_ratio: [u32; 2],
    pub fade_in: u32,
    pub fade_out: u32,
    pub duck: Option<Duck>,
    pub doppler: Option<Doppler>,
    pub pan: f32,
    pub automation: Automation,
}
impl Default for Stem {
    fn default() -> Self {
        Self {
            id: String::new(),
            role: Role::Dialogue,
            source: String::new(),
            media: None,
            sha256: String::new(),
            at: 0,
            source_in: 0,
            samples: 0,
            gain_ratio: [1, 1],
            fade_in: 0,
            fade_out: 0,
            duck: None,
            doppler: None,
            pan: 0.0,
            automation: Automation::default(),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Duck {
    pub key: String,
    pub depth_db: f32,
    pub threshold_db: f32,
    pub attack: u32,
    pub release: u32,
}
impl Default for Duck {
    fn default() -> Self {
        Self {
            key: String::new(),
            depth_db: 6.0,
            threshold_db: -30.0,
            attack: 960,
            release: 24_000,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Doppler {
    pub apex: i64,
    pub speed: f32,
    pub closest: f32,
    pub sound_speed: f32,
}
impl Default for Doppler {
    fn default() -> Self {
        Self {
            apex: 0,
            speed: 0.0,
            closest: 1.0,
            sound_speed: 343.0,
        }
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Automation {
    pub gain: Vec<Knot>,
    pub pan: Vec<Knot>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Knot {
    pub at: u64,
    pub value: f32,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MixState {
    pub duck: BTreeMap<String, f64>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MixBlock {
    pub pcm: Vec<f32>,
    pub max_duck_db: f32,
}
pub fn validate(stems: &[Stem]) -> Result<()> {
    let mut by_id: BTreeMap<&str, &Stem> = BTreeMap::new();
    for s in stems {
        ensure!(
            !s.id.is_empty() && by_id.insert(s.id.as_str(), s).is_none(),
            "stem id"
        );
        ensure!(
            !s.source.is_empty()
                && s.sha256.len() == 64
                && s.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "stem {:?}: source",
            s.id
        );
        ensure!(
            s.samples > 0
                && s.source_in.checked_add(s.samples).is_some()
                && s.gain_ratio[1] != 0
                && s.gain_ratio[0] as f64 / (s.gain_ratio[1] as f64) <= 64.0
                && s.fade_in as u64 + s.fade_out as u64 <= s.samples
                && s.pan.is_finite()
                && (-1.0..=1.0).contains(&s.pan),
            "stem {:?}: placement",
            s.id
        );
        for (ks, lo, hi) in [
            (&s.automation.gain, 0.0, 64.0),
            (&s.automation.pan, -1.0, 1.0),
        ] {
            ensure!(
                ks.windows(2).all(|w| w[0].at < w[1].at)
                    && ks.iter().all(|k| k.at <= s.samples
                        && k.value.is_finite()
                        && (lo..=hi).contains(&k.value)),
                "stem {:?}: automation",
                s.id
            );
        }
        if let Some(d) = &s.duck {
            ensure!(
                !d.key.is_empty()
                    && d.depth_db.is_finite()
                    && d.depth_db > 0.0
                    && d.depth_db <= 60.0
                    && d.threshold_db.is_finite()
                    && (-120.0..=0.0).contains(&d.threshold_db)
                    && d.attack as u64 <= 480_000
                    && d.release as u64 <= 480_000,
                "stem {:?}: duck",
                s.id
            );
        }
        if let Some(d) = &s.doppler {
            ensure!(
                d.closest.is_finite()
                    && d.closest > 0.0
                    && d.sound_speed.is_finite()
                    && d.sound_speed > 0.0
                    && d.speed.is_finite()
                    && d.speed.abs() < d.sound_speed
                    && d.apex >= 0
                    && d.apex as u64 <= s.samples,
                "stem {:?}: doppler",
                s.id
            );
        }
    }
    for s in stems {
        if let Some(d) = &s.duck {
            let key = by_id
                .get(d.key.as_str())
                .ok_or_else(|| anyhow!("stem {:?}: duck key", s.id))?;
            ensure!(
                key.id != s.id && key.role == Role::Dialogue && key.duck.is_none(),
                "stem {:?}: duck key",
                s.id
            );
        }
    }
    Ok(())
}
pub fn active(stem: &Stem, start: u64, len: usize) -> bool {
    let (a, b) = (stem.at as i128, stem.at as i128 + stem.samples as i128);
    len > 0 && a < start as i128 + len as i128 && b > (start as i128)
}
struct DuckState<'a> {
    det: Option<(&'a [f32], &'a Stem)>,
    threshold: f64,
    depth: f64,
    attack: f64,
    release: f64,
    gain: f64,
}
fn detector_hot(det: Option<(&[f32], &Stem)>, t: u64, threshold: f64) -> bool {
    let Some((buf, key)) = det else { return false };
    let local = t as i128 - key.at as i128;
    let idx = key.source_in as i128 + local;
    let frames = buf.len() / 2;
    if local < 0 || local >= key.samples as i128 || idx < 0 || idx >= frames as i128 {
        return false;
    }
    let i = idx as usize;
    (buf[2 * i].abs().max(buf[2 * i + 1].abs()) as f64) > threshold
}
pub fn mix_block(
    stems: &[Stem],
    media: &BTreeMap<String, Vec<f32>>,
    start: u64,
    len: usize,
    state: &mut MixState,
) -> Result<MixBlock> {
    if len == 0 {
        return Ok(MixBlock::default());
    }
    let mut order: Vec<&Stem> = stems.iter().filter(|s| active(s, start, len)).collect();
    order.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    let by_id: BTreeMap<&str, &Stem> = stems.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut acc = vec![0.0f64; len * 2];
    let mut min_duck = 1.0f64;
    for &s in order.iter() {
        let buf = media
            .get(&s.id)
            .ok_or_else(|| anyhow!("missing media for {:?}", s.id))?;
        ensure!(buf.len() % 2 == 0, "stem {:?}: media", s.id);
        let frames = buf.len() / 2;
        let lo = (start as i128).max(s.at as i128).max(0);
        let hi = (start as i128 + len as i128).min(s.at as i128 + s.samples as i128);
        let (from, to) = if hi <= lo {
            (0, 0)
        } else {
            (lo as u64, hi as u64)
        };
        let base = s.gain_ratio[0] as f64 / s.gain_ratio[1] as f64;
        let (pl, pr) = pan_gains(s.pan as f64);
        let mut duck: Option<DuckState<'_>> = None;
        if let Some(d) = &s.duck {
            let key = *by_id
                .get(d.key.as_str())
                .ok_or_else(|| anyhow!("stem {:?}: duck key {:?}", s.id, d.key))?;
            ensure!(
                !active(key, start, len) || media.contains_key(&key.id),
                "missing detector {:?}",
                key.id
            );
            duck = Some(DuckState {
                det: media.get(&key.id).map(|b| (b.as_slice(), key)),
                threshold: 10f64.powf((d.threshold_db as f64) / 20.0),
                depth: 10f64.powf(-(d.depth_db as f64) / 20.0),
                attack: coef(d.attack),
                release: coef(d.release),
                gain: state
                    .duck
                    .get(&s.id)
                    .copied()
                    .unwrap_or(1.0)
                    .clamp(0.0, 1.0),
            });
        }
        let auto_gain = !s.automation.gain.is_empty();
        let auto_pan = !s.automation.pan.is_empty();
        let doppler = s.doppler.is_some();
        for t in from..to {
            let idx = s.source_in as i128 + t as i128 - s.at as i128;
            let local = (t as i128 - s.at as i128) as u64;
            let (l, r) = if doppler {
                read_linear(buf, frames, source_frame_at(s, t))
            } else if idx >= 0 && idx < frames as i128 {
                let i = idx as usize;
                (buf[2 * i] as f64, buf[2 * i + 1] as f64)
            } else {
                (0.0, 0.0)
            };
            let gain =
                base * if auto_gain {
                    curve(&s.automation.gain, local as f64, 1.0)
                } else {
                    1.0
                } * fade_gain(s, local);
            let (gl, gr) = if auto_pan {
                pan_gains(curve(&s.automation.pan, local as f64, s.pan as f64))
            } else {
                (pl, pr)
            };
            let (mut dl, mut dr) = (l * gain * gl, r * gain * gr);
            if let Some(run) = duck.as_mut() {
                let target = if detector_hot(run.det, t, run.threshold) {
                    run.depth
                } else {
                    1.0
                };
                let c = if target < run.gain {
                    run.attack
                } else {
                    run.release
                };
                let next = target + (run.gain - target) * c;
                run.gain = if target >= 1.0 && (next - 1.0).abs() <= SNAP {
                    1.0
                } else {
                    next
                };
                min_duck = min_duck.min(run.gain);
                dl *= run.gain;
                dr *= run.gain;
            }
            let o = (t - start) as usize * 2;
            acc[o] += dl;
            acc[o + 1] += dr;
        }
        if let Some(run) = duck {
            state.duck.insert(s.id.clone(), run.gain);
        }
    }
    state
        .duck
        .retain(|id, _| order.iter().any(|s| s.duck.is_some() && &s.id == id));
    Ok(MixBlock {
        pcm: acc.into_iter().map(|x| x as f32).collect(),
        max_duck_db: if min_duck > 0.0 && min_duck < 1.0 {
            (-20.0 * min_duck.log10()) as f32
        } else {
            0.0
        },
    })
}
pub fn source_frame_at(stem: &Stem, record: u64) -> f64 {
    let at = stem.at as f64;
    let local = record as f64 - at;
    let mapped = match &stem.doppler {
        None => local,
        Some(d) => emission(stem.at as f64 + d.apex as f64, record as f64, d) - at,
    };
    stem.source_in as f64 + mapped
}
fn emission(apex: f64, record: f64, d: &Doppler) -> f64 {
    let (c, v, dist) = (d.sound_speed as f64, d.speed as f64, d.closest as f64);
    let tau = (record - apex) / SR;
    let a = c * c - v * v;
    if a <= f64::EPSILON || dist <= 0.0 || !tau.is_finite() {
        return record;
    }
    let b = 2.0 * (dist * c + v * v * tau);
    let cc = -(v * v * tau * tau);
    let root = (b * b - 4.0 * a * cc).max(0.0).sqrt();
    let k = if b >= 0.0 {
        -2.0 * cc / (b + root)
    } else {
        (-b + root) / (2.0 * a)
    };
    record - k * SR
}
fn coef(tau: u32) -> f64 {
    if tau == 0 {
        0.0
    } else {
        (-1.0 / tau as f64).exp()
    }
}
fn fade_gain(stem: &Stem, local: u64) -> f64 {
    let mut g = 1.0;
    let fi = stem.fade_in as u64;
    if fi > 0 && local < fi {
        g *= local as f64 / fi as f64;
    }
    let fo = stem.fade_out as u64;
    if fo > 0 && stem.samples - local <= fo {
        let left = stem.samples.saturating_sub(local).min(fo);
        g *= left.saturating_sub(1) as f64 / fo.saturating_sub(1).max(1) as f64;
    }
    g
}
fn curve(ks: &[Knot], x: f64, default: f64) -> f64 {
    if ks.is_empty() {
        return default;
    }
    let (first, last) = (ks[0], ks[ks.len() - 1]);
    if x <= first.at as f64 {
        return first.value as f64;
    }
    if x >= last.at as f64 {
        return last.value as f64;
    }
    let i = ks.partition_point(|k| (k.at as f64) <= x);
    let (a, b) = (ks[i - 1], ks[i]);
    let span = b.at as f64 - a.at as f64;
    if span <= 0.0 {
        return b.value as f64;
    }
    a.value as f64 + (b.value as f64 - a.value as f64) * ((x - a.at as f64) / span)
}
fn pan_gains(pan: f64) -> (f64, f64) {
    let theta = (pan.clamp(-1.0, 1.0) + 1.0) * std::f64::consts::FRAC_PI_4;
    (
        (std::f64::consts::SQRT_2 * theta.cos()).clamp(0.0, 1.0),
        (std::f64::consts::SQRT_2 * theta.sin()).clamp(0.0, 1.0),
    )
}
fn read_linear(buf: &[f32], frames: usize, pos: f64) -> (f64, f64) {
    if !(0.0..frames as f64).contains(&pos) {
        return (0.0, 0.0);
    }
    let i = pos.floor() as usize;
    let f = pos - i as f64;
    let (l0, r0) = (buf[2 * i] as f64, buf[2 * i + 1] as f64);
    let (l1, r1) = if i + 1 < frames {
        (buf[2 * i + 2] as f64, buf[2 * i + 3] as f64)
    } else {
        (0.0, 0.0)
    };
    (l0 + (l1 - l0) * f, r0 + (r1 - r0) * f)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn stem(id: &str, n: u64) -> Stem {
        Stem {
            id: id.into(),
            source: "x.wav".into(),
            sha256: "0".repeat(64),
            samples: n,
            ..Stem::default()
        }
    }
    fn flat(n: usize, v: f32) -> Vec<f32> {
        vec![v; 2 * n]
    }
    fn mk(items: &[(&Stem, Vec<f32>)]) -> BTreeMap<String, Vec<f32>> {
        items
            .iter()
            .map(|(s, b)| (s.id.clone(), b.clone()))
            .collect()
    }
    fn run(stems: &[Stem], m: &BTreeMap<String, Vec<f32>>, n: usize) -> MixBlock {
        mix_block(stems, m, 0, n, &mut MixState::default()).unwrap()
    }

    #[test]
    fn gain_fade_and_pan() {
        let mut s = stem("s", 16);
        s.gain_ratio = [6, 5];
        s.fade_in = 4;
        s.fade_out = 4;
        s.pan = -1.0;
        let m = mk(&[(&s, flat(16, 0.8))]);
        let b = run(&[s], &m, 16);
        assert!((b.pcm[8] - 0.96).abs() < 1e-6);
        assert_eq!((b.pcm[0], b.pcm[30], b.pcm[31]), (0.0, 0.0, 0.0));
        assert!((20.0 * (b.pcm[8] as f64 / 0.8).log10() - 1.583625).abs() < 1e-4);
    }

    #[test]
    fn doppler_apex_and_pitch() {
        let mut s = stem("d", 3000);
        s.at = 1000;
        s.source_in = 1000;
        s.doppler = Some(Doppler {
            apex: 1000,
            speed: 34.3,
            closest: 0.001,
            sound_speed: 343.0,
        });
        assert!((source_frame_at(&s, 2000) - 2000.0).abs() < 1e-9);
        let (a, b) = (
            source_frame_at(&s, 1501) - source_frame_at(&s, 1500),
            source_frame_at(&s, 2501) - source_frame_at(&s, 2500),
        );
        assert!((1.05..1.2).contains(&a) && (0.8..0.95).contains(&b));
        let m = mk(&[(&s, (0..8000).flat_map(|i| [i as f32 / 1000.0; 2]).collect())]);
        assert_eq!(run(&[s], &m, 3000).pcm[4000], 2.0);
    }

    #[test]
    fn duck_depth_alignment_and_release() {
        let mut v = stem("v", 48_000);
        v.at = 48_000;
        v.source_in = 14_400;
        v.gain_ratio = [0, 1]; // isolate the bed; the detector is pre-gain
        let mut d = stem("d", 144_000);
        d.role = Role::Music;
        d.duck = Some(Duck {
            key: "v".into(),
            depth_db: 6.0,
            threshold_db: -20.0,
            attack: 0,
            release: 48,
        });
        let mut vb = vec![0.0f32; 62_400 * 2];
        for i in 14_400..62_400 {
            vb[2 * i] = 0.5;
            vb[2 * i + 1] = 0.5;
        }
        let m = mk(&[(&v, vb), (&d, flat(144_000, 1.0))]);
        let stems = [v, d];
        let mut st = MixState::default();
        assert_eq!(
            mix_block(&stems, &m, 0, 48_000, &mut st)
                .unwrap()
                .max_duck_db,
            0.0
        );
        let b = mix_block(&stems, &m, 48_000, 48_000, &mut st).unwrap();
        assert!((b.max_duck_db - 6.0).abs() < 1e-3);
        assert!((b.pcm[0] as f64 - 10f64.powf(-0.3)).abs() < 1e-6);
        let tail = mix_block(&stems, &m, 96_000, 48_000, &mut st).unwrap();
        assert!((tail.pcm[95_998] - 1.0).abs() < 1e-9 && st.duck["d"] == 1.0);
    }

    #[test]
    fn split_invariance() {
        let mut bed = stem("bed", 3000);
        bed.gain_ratio = [6, 5];
        bed.pan = 0.25;
        bed.fade_in = 40;
        bed.automation.gain = vec![
            Knot { at: 0, value: 1.0 },
            Knot {
                at: 1500,
                value: 0.7,
            },
        ];
        bed.duck = Some(Duck {
            key: "v".into(),
            depth_db: 4.0,
            threshold_db: -40.0,
            attack: 80,
            release: 600,
        });
        let mut v = stem("v", 1000);
        v.at = 300;
        v.source_in = 100;
        let mut fly = stem("fly", 1200);
        fly.at = 400;
        fly.doppler = Some(Doppler {
            apex: 600,
            speed: 20.0,
            closest: 0.5,
            sound_speed: 343.0,
        });
        let m = mk(&[
            (&bed, flat(3000, 0.3)),
            (
                &v,
                (0..1400)
                    .map(|i| (i * 37) as f32 % 100.0 / 100.0 - 0.5)
                    .flat_map(|x| [x, -x])
                    .collect(),
            ),
            (&fly, flat(1200, 0.2)),
        ]);
        let stems = [bed, v, fly];
        let full = run(&stems, &m, 3000);
        let mut st = MixState::default();
        let mut pcm = Vec::new();
        for (s, n) in [(0, 1), (1, 399), (400, 1100), (1500, 1499), (2999, 1)] {
            pcm.extend(mix_block(&stems, &m, s, n, &mut st).unwrap().pcm);
        }
        assert!(
            pcm.iter()
                .zip(&full.pcm)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
    }
}
