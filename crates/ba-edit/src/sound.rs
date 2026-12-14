//! Sound has its own dependency clock: fixed 500 ms PCM blocks with exact
//! envelope checkpoints; one continuous, reusable AAC print after mastering.
use crate::{
    Project, Timeline,
    cache::{self, Payload},
    codec::{self, Packets},
    meter::{self, Meter},
    mix::{self, MixState, Stem},
};
use anyhow::{Context, Result, bail, ensure};
use ba_frames::{file_hash, key, sha256};
use hound::{SampleFormat, WavReader};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, io::Cursor};

const BLOCK: usize = 24_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SoundProof {
    pub mastering: crate::Mastering,
    pub samples: u64,
    pub meter: Meter,
    pub max_duck_db: f32,
    pub reduction_db: f64,
    pub blocks: Vec<String>,
    pub pcm_keys: Vec<String>,
    pub aac: String,
}

pub(crate) struct Sound {
    pub proof: SoundProof,
    pub pcm: Vec<f32>,
    pub audio: Packets,
    pub remixed: Vec<[u64; 2]>,
    pub encoded: bool,
}

type Checkpoint = BTreeMap<String, u64>;
fn checkpoint(state: &MixState) -> Checkpoint {
    state
        .duck
        .iter()
        .map(|(id, v)| (id.clone(), v.to_bits()))
        .collect()
}

struct Block {
    samples: Vec<f32>,
    duck: f32,
    state: Checkpoint,
}

impl Payload for Block {
    fn pack(&self) -> Result<Vec<u8>> {
        let mut data = Vec::with_capacity(self.samples.len() * 4 + 128);
        cache::append(
            &mut data,
            &serde_json::to_vec(&(self.duck.to_bits(), &self.state))?,
        )?;
        for s in &self.samples {
            data.extend(s.to_le_bytes());
        }
        Ok(data)
    }
    fn unpack(mut data: &[u8]) -> Result<Self> {
        let (depth, state): (u32, Checkpoint) = serde_json::from_slice(cache::take(&mut data)?)?;
        ensure!(data.len().is_multiple_of(8), "truncated stereo block");
        let samples = data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        Ok(Self {
            samples,
            duck: f32::from_bits(depth),
            state,
        })
    }
}

pub(crate) fn wave_length(file: &std::path::Path) -> Result<u64> {
    let reader = WavReader::open(file)?;
    let s = reader.spec();
    ensure!(
        s.sample_rate == 48_000
            && (1..=2).contains(&s.channels)
            && reader.duration() > 0
            && matches!(
                (s.sample_format, s.bits_per_sample),
                (SampleFormat::Int, 16 | 24 | 32) | (SampleFormat::Float, 32)
            ),
        "expected nonempty 48 kHz mono/stereo PCM16/24/32 or float32 WAV"
    );
    Ok(reader.duration().into())
}

fn wave(project: &Project, s: &Stem) -> Result<Vec<f32>> {
    let bytes = fs::read(project.media(&s.source)?)?;
    ensure!(sha256(&bytes) == s.sha256, "changed WAV: {}", s.id);
    let pcm = decode_wave(&bytes)?;
    ensure!(
        s.source_in + s.samples <= pcm.len() as u64 / 2,
        "not enough source samples for {}",
        s.id
    );
    Ok(pcm)
}

pub(crate) fn decode_wave(bytes: &[u8]) -> Result<Vec<f32>> {
    let mut wav = WavReader::new(Cursor::new(bytes)).context("expected 48 kHz WAV")?;
    let spec = wav.spec();
    ensure!(
        spec.sample_rate == 48000 && (1..=2).contains(&spec.channels),
        "expected mono/stereo 48 kHz WAV"
    );
    let pcm = match (spec.sample_format, spec.bits_per_sample) {
        (SampleFormat::Float, 32) => wav.samples::<f32>().collect::<hound::Result<Vec<f32>>>()?,
        (SampleFormat::Int, bits @ (16 | 24 | 32)) => {
            let norm = (1_u32 << (bits - 1)) as f32;
            wav.samples::<i32>()
                .map(|s| s.map(|v| v as f32 / norm))
                .collect::<hound::Result<_>>()?
        }
        _ => bail!("unsupported WAV depth; expected PCM16/24/32 or float32"),
    };
    ensure!(
        !pcm.is_empty() && pcm.iter().all(|v| v.is_finite()),
        "invalid PCM"
    );
    Ok(if spec.channels == 1 {
        pcm.into_iter().flat_map(|x| [x, x]).collect()
    } else {
        pcm
    })
}

pub(crate) fn render(project: &Project, t: &Timeline) -> Result<Sound> {
    let n = usize::try_from(t.samples()?)?;
    let mut media = BTreeMap::new();
    let mut state = MixState::default();
    let mut pcm = Vec::with_capacity(n * 2);
    let mut blocks = Vec::new();
    let mut pcm_keys = Vec::new();
    let mut remixed = Vec::new();
    let mut depth = 0f32;
    for s in t.stems.iter().filter(|s| mix::active(s, 0, n)) {
        ensure!(
            file_hash(&project.media(&s.source)?)? == s.sha256,
            "changed stem: {}",
            s.id
        );
    }
    for start in (0..n).step_by(BLOCK) {
        let len = BLOCK.min(n - start);
        let start = start as u64;
        let mut active: Vec<_> = t
            .stems
            .iter()
            .filter(|s| mix::active(s, start, len))
            .collect();
        active.sort_by_key(|s| &s.id);
        state
            .duck
            .retain(|id, _| active.iter().any(|s| s.duck.is_some() && &s.id == id));
        let id = key(
            "pcm48.stereo:v2",
            &(start, len, &active, checkpoint(&state)),
        )?;
        let block = cache::cached(&project.state, &id, || {
            for s in active {
                if !media.contains_key(&s.id) {
                    media.insert(s.id.clone(), wave(project, s)?);
                }
            }
            let b = mix::mix_block(&t.stems, &media, start, len, &mut state)?;
            Ok(Block {
                samples: b.pcm,
                duck: b.max_duck_db,
                state: checkpoint(&state),
            })
        })?;
        ensure!(
            block.value.samples.len() == len * 2,
            "invalid cached sample count"
        );
        if !block.hit {
            remixed.push([start, start + len as u64]);
        }
        depth = depth.max(block.value.duck);
        pcm.extend(block.value.samples);
        blocks.push(block.digest);
        pcm_keys.push(id);
        state.duck = block
            .value
            .state
            .into_iter()
            .map(|(k, x)| (k, f64::from_bits(x)))
            .collect();
    }
    // Stereo-linked attenuation, never boost. Leave AAC headroom, then
    // independently gate decoded true peak before publication.
    let [n_gain, d_gain] = t.mastering.gain_ratio;
    let master = n_gain as f32 / d_gain as f32;
    if master != 1.0 {
        pcm.iter_mut().for_each(|x| *x *= master);
    }
    let mut meter = meter::measure(&pcm)?;
    let reduction_db = meter.true_peak_dbtp.map_or(0.0, |p| {
        (p - f64::from(t.mastering.ceiling_mdbtp) / 1000. + 0.5).max(0.0)
    });
    if reduction_db > 0.0 {
        let gain = 10f64.powf(-reduction_db / 20.0) as f32;
        pcm.iter_mut().for_each(|x| *x *= gain);
        meter = meter::measure(&pcm)?;
    }
    let id = key(
        "aac-lc.192k:v1",
        &(
            codec::identity()?,
            n,
            &blocks,
            master.to_bits(),
            reduction_db.to_bits(),
        ),
    )?;
    let aac = cache::cached(&project.state, &id, || codec::audio(&pcm))?;
    let proof = SoundProof {
        mastering: t.mastering,
        samples: n as u64,
        meter,
        max_duck_db: depth,
        reduction_db,
        blocks,
        pcm_keys,
        aac: aac.digest,
    };
    Ok(Sound {
        proof,
        pcm,
        audio: aac.value,
        remixed,
        encoded: !aac.hit,
    })
}

/// Snapshot-pinned stereo playback source. Pull small ranges on the host's
/// decode worker, then advance `time::Playback` from the device callback.
/// Seeking reads only intersecting blocks; obsolete edits can finish playing.
pub struct AudioSource {
    pub revision: u64,
    pub samples: u64,
    pub(crate) root: std::path::PathBuf,
    pub(crate) proof: SoundProof,
}

impl AudioSource {
    pub fn read(&self, start: u64, len: usize) -> Result<Vec<f32>> {
        let end = start.checked_add(len as u64).context("sample overflow")?;
        ensure!(
            end <= self.samples && len <= 480_000,
            "audio range outside cut or over ten seconds"
        );
        let mut dst = Vec::with_capacity(len * 2);
        let mut pos = start as usize;
        let gain = 10f64.powf(-self.proof.reduction_db / 20.0) as f32;
        let [n, d] = self.proof.mastering.gain_ratio;
        let master = n as f32 / d as f32;
        while pos < end as usize {
            let i = pos / BLOCK;
            let id = self.proof.pcm_keys.get(i).context("missing block key")?;
            let b =
                cache::cached::<Block>(&self.root, id, || bail!("missing PCM block {i}; rebuild"))?;
            ensure!(
                self.proof.blocks.get(i) == Some(&b.digest),
                "PCM block mismatch"
            );
            let from = pos % BLOCK;
            let count = (end as usize - pos).min(BLOCK - from);
            let data = b
                .value
                .samples
                .get(from * 2..(from + count) * 2)
                .context("short PCM block")?;
            dst.extend(data.iter().map(|s| s * master * gain));
            pos += count;
        }
        Ok(dst)
    }
}

pub(crate) fn check_meter(decoded: &[f32], mastering: crate::Mastering) -> Result<Meter> {
    let ceiling = f64::from(mastering.ceiling_mdbtp) / 1000.;
    let m = meter::measure(decoded)?;
    ensure!(
        m.true_peak_dbtp.is_none_or(|p| p <= ceiling),
        "AAC true peak exceeds {ceiling} dBTP ({:?}); reduce the source gain",
        m.true_peak_dbtp
    );
    Ok(m)
}
