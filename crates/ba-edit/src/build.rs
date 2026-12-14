//! Compile to independent video packet runs and one sample-clocked soundtrack.
//! A build owns an immutable revision. Only the final pointer replacement
//! needs to contend with other writers.
use crate::{
    evidence::{PeakLevel, Sheets, ThumbPage},
    meter::{Alignment, Meter},
    mp4::Timing,
    picture::Cut,
    sound, *,
};
use anyhow::{Context, Result, bail, ensure};
use ba_frames::{Report, file_hash, json, key};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BeatCheck {
    pub id: String,
    pub sample: i64,
    pub frame: i64,
    pub residual: i64,
    pub locked: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Qa {
    pub timing: Timing,
    pub decoded_frames: u32,
    pub black_frames: Vec<u32>,
    pub decoded_sound: Meter,
    /// None = ambiguous or silent, never a fabricated zero.
    pub alignment: Vec<Alignment>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Movie {
    pub profile: Profile,
    pub file: String,
    pub blake3: String,
    pub sha256: String,
    pub bytes: u64,
    pub segments: Vec<Segment>,
    pub qa: Qa,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Build {
    pub revision: u64,
    pub root: String,
    pub timeline: String,
    pub generation: String,
    pub sources: BTreeMap<String, Report>,
    pub movies: Vec<Movie>,
    pub sound: SoundProof,
    pub remixed: Vec<[u64; 2]>,
    pub aac_encoded: bool,
    pub beats: Vec<BeatCheck>,
    pub cuts: Vec<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Current {
    revision: u64,
    generation: String,
    proof: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MediaIndex {
    pub revision: u64,
    pub generation: String,
    pub media_id: String,
    pub movie: PathBuf,
    pub timing: Timing,
    pub thumbnail_pages: Vec<ThumbPage>,
    pub peak_levels: Vec<PeakLevel>,
    pub directory: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sheet {
    pub revision: u64,
    pub generation: String,
    pub directory: PathBuf,
    pub sheets: Sheets,
}

fn verify_movie(
    t: &Timeline,
    path: &Path,
    profile: Profile,
    segments: &[Segment],
    reference: &[f32],
) -> Result<Qa> {
    let v = profile.video(t);
    let timing = mp4::inspect(path)?;
    ensure!(
        timing.audio_samples == reference.len() as u64 / 2
            && timing.priming > 0
            && timing.frames == t.end()
            && timing.size == v.size
            && timing.video_timescale == t.rate.num
            && timing.frame_delta == t.rate.den
            && timing
                .keyframes
                .iter()
                .copied()
                .eq(segments.iter().map(|s| s.at[0])),
        "unexpected MP4 timing, raster, priming or random access points"
    );
    let mut black_frames = Vec::new();
    let mut decoded_frames = 0;
    let decoded = codec::decode(path, v, t.end(), reference.len() / 2, |f, planes| {
        let black = if v.hdr {
            planes[0]
                .as_chunks::<2>()
                .0
                .iter()
                .all(|x| u16::from_le_bytes(*x) <= 68)
        } else {
            planes[0].iter().all(|&y| y <= 17)
        };
        if black {
            black_frames.push(f);
        }
        decoded_frames += 1;
        Ok(())
    })?;
    let decoded_sound = sound::check_meter(&decoded, t.mastering)?;
    let alignment = meter::alignment(reference, &decoded)?;
    for a in &alignment {
        if let Some(lag) = a.lag_samples {
            ensure!(lag == 0, "decoded AAC lags {lag} samples at {}", a.at);
        }
    }
    Ok(Qa {
        timing,
        decoded_frames,
        black_frames,
        decoded_sound,
        alignment,
    })
}

fn beats(t: &Timeline) -> Result<Vec<BeatCheck>> {
    let locked: BTreeSet<_> = t.clips.iter().filter_map(|c| c.beat.as_ref()).collect();
    t.beats
        .iter()
        .map(|b| {
            Ok(BeatCheck {
                id: b.id.clone(),
                sample: b.sample,
                frame: t.rate.nearest_frame(b.sample)?,
                residual: t.rate.residual(b.sample)?,
                locked: locked.contains(&b.id),
            })
        })
        .collect()
}

impl Project {
    pub fn build(&self, expected_revision: Option<u64>) -> Result<Build> {
        self.build_with(expected_revision, |_, run, _| {
            bail!("missing scene frames {run:?}; render this take to the shared frame store")
        })
    }

    /// A host may supply a renderer for sealed scene misses. It receives the
    /// same fresh staging contract as `render.sequence`, once per dirty run.
    pub fn build_with(
        &self,
        expected_revision: Option<u64>,
        mut render: impl FnMut(&ba_frames::Frozen, &[i32], &Path) -> Result<()>,
    ) -> Result<Build> {
        let head = self.summary()?;
        let t = self.resolve(&head.catalog, &head.catalog.active, head.revision)?;
        ensure!(
            expected_revision.is_none_or(|rev| rev == t.revision),
            "REV_CONFLICT: current {}",
            t.revision
        );
        ensure!(t.end() > 0, "empty cut");
        let root = head.root;
        let masters = self.root.join("masters");
        fs::create_dir_all(&masters)?;
        let stage = tempfile::Builder::new()
            .prefix(".build-")
            .tempdir_in(&masters)?;
        // The nonce belongs only to publication. A damaged old generation
        // can be replaced without ever writing through a reader's open file.
        let generation = key("generation:v1", &(&root, stage.path().file_name()))?;
        codec::identity()?;
        let cut = Cut::compile(self, &t, &mut render)?;
        let sound = sound::render(self, &t)?;
        let mut movies = Vec::new();
        for &profile in &t.profiles {
            let v = profile.video(&t);
            let (playlist, segments) = cut.playlist(v)?;
            let file = format!("{}.mp4", profile.name());
            let path = stage.path().join(&file);
            codec::mux(&path, v, &playlist, &sound.audio, t.samples()?)?;
            drop(playlist);
            fs::OpenOptions::new().write(true).open(&path)?.sync_all()?;
            let qa = verify_movie(&t, &path, profile, &segments, &sound.pcm)?;
            let (blake3, sha256, bytes) = blob::digest(&path)?;
            movies.push(Movie {
                profile,
                file,
                blake3,
                sha256,
                bytes,
                segments,
                qa,
            });
        }
        let build = Build {
            revision: t.revision,
            root,
            timeline: head.catalog.active,
            generation: generation.clone(),
            sources: cut.sources,
            movies,
            sound: sound.proof,
            remixed: sound.remixed,
            aac_encoded: sound.encoded,
            beats: beats(&t)?,
            cuts: t.clips.iter().skip(1).map(|c| c.at[0]).collect(),
        };
        let proof = stage.path().join("proof.json");
        json(&proof, &build)?;
        let current = Current {
            revision: t.revision,
            generation: generation.clone(),
            proof: file_hash(&proof)?,
        };
        self.promote(&t, || {
            fs::rename(stage.path(), masters.join(&generation))?;
            ba_frames::sync_dir(&masters)?;
            json(&masters.join("current.json"), &current)
        })?;
        Ok(build)
    }

    fn published(&self, rev: Option<u64>) -> Result<(Timeline, Build, PathBuf)> {
        let head = self.summary()?;
        let t = self.resolve(&head.catalog, &head.catalog.active, head.revision)?;
        let masters = self.root.join("masters");
        let current: Current = project::load(&masters.join("current.json"))?;
        ensure!(
            rev.is_none_or(|r| r == t.revision) && current.revision == t.revision,
            "REV_CONFLICT: build the current revision first"
        );
        ensure!(
            current.generation.len() == 64
                && current.generation.bytes().all(|b| b.is_ascii_hexdigit()),
            "bad generation"
        );
        let dir = masters.join(&current.generation);
        let proof = fs::read(dir.join("proof.json"))?;
        ensure!(ba_frames::sha256(&proof) == current.proof, "damaged proof");
        let b: Build = serde_json::from_slice(&proof)?;
        ensure!(
            b.revision == t.revision
                && b.generation == current.generation
                && b.root == head.root
                && b.timeline == head.catalog.active
                && b.movies
                    .iter()
                    .map(|m| m.profile)
                    .eq(t.profiles.iter().copied()),
            "stale or incomplete generation"
        );
        for m in &b.movies {
            ensure!(
                m.file == format!("{}.mp4", m.profile.name())
                    && file_hash(&dir.join(&m.file))? == m.sha256,
                "changed master: {}",
                m.file
            );
        }
        Ok((t, b, dir))
    }

    pub fn audio_source(&self, rev: Option<u64>) -> Result<AudioSource> {
        let (t, b, _) = self.published(rev)?;
        Ok(AudioSource {
            revision: t.revision,
            samples: b.sound.samples,
            root: self.state.clone(),
            proof: b.sound,
        })
    }

    pub fn verify(&self, rev: Option<u64>) -> Result<Build> {
        let (t, mut b, dir) = self.published(rev)?;
        let sound = sound::render(self, &t)?;
        ensure!(
            sound.proof.blocks == b.sound.blocks && sound.proof.aac == b.sound.aac,
            "mix drift"
        );
        for m in &mut b.movies {
            m.qa = verify_movie(&t, &dir.join(&m.file), m.profile, &m.segments, &sound.pcm)?;
        }
        b.beats = beats(&t)?;
        Ok(b)
    }

    pub fn sheet(&self, rev: Option<u64>) -> Result<Sheet> {
        let (t, b, dir) = self.published(rev)?;
        let beat_frames: Vec<u32> = b
            .beats
            .iter()
            .filter_map(|b| u32::try_from(b.frame).ok())
            .filter(|&f| f < t.end())
            .collect();
        let mut wanted: BTreeSet<_> = evidence::sampled(t.end()).into_iter().collect();
        for &cut in &b.cuts {
            wanted.extend(evidence::seam(cut, t.end()));
        }
        for &beat in &beat_frames {
            wanted.extend(evidence::beat_frames(beat, t.end()));
        }
        let frames = thumbnails(&t, &b.movies[0], &dir, |i| wanted.contains(&i))?;
        let directory = self.state.join("review").join(&b.generation).join("sheets");
        let sheets = evidence::sheets(&directory, t.end(), &b.cuts, &beat_frames, |i| {
            frames.get(&i).cloned().context("missing thumbnail")
        })?;
        json(&directory.join("sheets.json"), &sheets)?;
        Ok(Sheet {
            revision: t.revision,
            generation: b.generation,
            directory,
            sheets,
        })
    }

    pub fn media_index(&self, rev: Option<u64>, step: u32) -> Result<MediaIndex> {
        ensure!(step > 0, "thumbnail stride must be positive");
        let (t, b, dir) = self.published(rev)?;
        let m = b
            .movies
            .iter()
            .find(|m| m.profile == Profile::Phone)
            .unwrap_or(&b.movies[0]);
        let directory = self
            .state
            .join("review")
            .join(&b.generation)
            .join(format!("index-{step}"));
        let mut atlas = evidence::Atlas::new(&directory, step);
        let v = m.profile.video(&t);
        codec::decode(
            &dir.join(&m.file),
            v,
            t.end(),
            t.samples()? as usize,
            |i, planes| {
                if i.is_multiple_of(step) {
                    atlas.push(i, color::to_rgb(v.size, planes, v.hdr)?)?;
                }
                Ok(())
            },
        )?;
        let thumbnail_pages = atlas.finish()?;
        let peak_levels = evidence::peaks(&sound::render(self, &t)?.pcm)?;
        let result = MediaIndex {
            revision: t.revision,
            generation: b.generation,
            media_id: m.blake3.clone(),
            movie: dir.join(&m.file).strip_prefix(&self.root)?.to_owned(),
            timing: m.qa.timing.clone(),
            thumbnail_pages,
            peak_levels,
            directory: directory.strip_prefix(&self.root)?.to_owned(),
        };
        json(&directory.join("index.json"), &result)?;
        Ok(result)
    }
}

fn thumbnails(
    t: &Timeline,
    m: &Movie,
    dir: &Path,
    want: impl Fn(u32) -> bool,
) -> Result<BTreeMap<u32, image::RgbImage>> {
    let v = m.profile.video(t);
    let mut out = BTreeMap::new();
    codec::decode(
        &dir.join(&m.file),
        v,
        t.end(),
        t.samples()? as usize,
        |i, planes| {
            if want(i) {
                out.insert(i, thumbnail(color::to_rgb(v.size, planes, v.hdr)?));
            }
            Ok(())
        },
    )?;
    Ok(out)
}

pub(crate) fn thumbnail(img: image::RgbImage) -> image::RgbImage {
    let (w, h) = img.dimensions();
    if w <= 320 && h <= 180 {
        return img;
    }
    let scale = (320.0 / f64::from(w)).min(180.0 / f64::from(h));
    image::imageops::thumbnail(
        &img,
        (f64::from(w) * scale).round().max(1.) as u32,
        (f64::from(h) * scale).round().max(1.) as u32,
    )
}
