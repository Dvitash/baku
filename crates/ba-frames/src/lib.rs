//! Shared by `render.sequence` and editorial source reads. A pathname is never a
//! hit. The renderer hands us *one* frozen dependency proof, not a scene callback
//! to execute for each frame. Render output directories are disposable copies.
use anyhow::{Context, Result, bail, ensure};
use ba_imaging::{ImageStats, PngChannels};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

#[cfg(feature = "test-hooks")]
pub static HASH_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn sha256(bytes: &[u8]) -> String {
    #[cfg(feature = "test-hooks")]
    HASH_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{:x}", Sha256::digest(bytes))
}

pub fn file_hash(path: &Path) -> Result<String> {
    #[cfg(feature = "test-hooks")]
    HASH_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// Callers use structs, tuples and sorted maps with explicit integer units.
pub fn key(domain: &str, value: &impl Serialize) -> Result<String> {
    #[cfg(feature = "test-hooks")]
    HASH_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update([0]);
    serde_json::to_writer(&mut hash, value)?;
    Ok(format!("{:x}", hash.finalize()))
}

pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Publish only complete bytes, replacing even a previous hard link by name.
pub fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing parent")?;
    fs::create_dir_all(parent)?;
    let mut file = NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    sync_dir(parent)
}

pub fn json(path: &Path, data: &impl Serialize) -> Result<()> {
    atomic(path, &serde_json::to_vec_pretty(data)?)
}

pub fn lock(path: &Path) -> Result<File> {
    fs::create_dir_all(path.parent().context("missing lock parent")?)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.lock()?;
    Ok(file)
}

/// A global change invalidates the whole take. Only an adapter with a
/// *proven* local footprint may put dependencies in `mapped` instead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frozen {
    pub scene: String,
    pub renderer: String,
    pub size: [u32; 2],
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mapped: BTreeMap<i32, String>,
}

impl Frozen {
    pub fn new(size: [u32; 2], scene: &impl Serialize, renderer: &impl Serialize) -> Result<Self> {
        Ok(Self {
            size,
            scene: key("scene:v1", scene)?,
            renderer: key("renderer:v1", renderer)?,
            mapped: BTreeMap::new(),
        })
    }

    pub fn frame_key(&self, frame: i32) -> Result<String> {
        key(
            "baku.source.png:v1",
            &(
                &self.scene,
                &self.renderer,
                self.size,
                frame,
                self.mapped.get(&frame),
            ),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub frame: i32,
    pub key: String,
    pub blob: String,
    pub pixels: String,
    pub bytes: u64,
    pub depth: u8,
    pub alpha: bool,
    pub stats: ImageStats,
}

/// Stored separately from ephemeral run statistics, so the same take always
/// has the same identity, whether freshly rendered or resumed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub frozen: Frozen,
    pub frames: Vec<Receipt>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Report {
    pub requested: usize,
    pub hit_verified: usize,
    pub rematerialized: usize,
    pub rendered: usize,
    pub rejected: usize,
    /// Inclusive, preserves source phase/stride.
    pub runs: Vec<[i32; 3]>,
}

pub fn path(dir: &Path, frame: i32) -> PathBuf {
    dir.join(format!("frame_{frame:04}.png"))
}

/// Split on discontinuities *before* applying the chunk cap. Passing a sparse
/// vector to a first/last renderer would overwrite intervening good frames.
pub fn runs(frames: &[i32], step: i32, limit: usize) -> impl Iterator<Item = &[i32]> {
    frames
        .chunk_by(move |a, b| a.checked_add(step) == Some(*b))
        .flat_map(move |run| run.chunks(limit.max(1)))
}

// A decoder can stop after the last IDAT scanline. Check all chunks including
// CRCs and IEND so that a truncated, partially flushed PNG cannot be accepted.
fn png_hash(data: &[u8], size: [u32; 2]) -> Result<Sha256> {
    ensure!(
        data.starts_with(b"\x89PNG\r\n\x1a\n"),
        "empty or invalid PNG"
    );
    let mut chunks = &data[8..];
    let mut hash = Sha256::new();
    hash.update(b"pixels:v1");
    loop {
        ensure!(chunks.len() >= 12, "truncated PNG: missing IEND");
        let n = u32::from_be_bytes(chunks[..4].try_into()?) as usize;
        ensure!(n <= chunks.len() - 12, "truncated PNG chunk");
        let chunk = &chunks[..12 + n];
        ensure!(
            crc32fast::hash(&chunk[4..8 + n]) == u32::from_be_bytes(chunk[8 + n..].try_into()?),
            "PNG CRC mismatch"
        );
        match &chunk[4..8] {
            b"IHDR" => {
                ensure!(
                    n == 13
                        && chunk[8..12] == size[0].to_be_bytes()
                        && chunk[12..16] == size[1].to_be_bytes(),
                    "expected PNG dimensions {}x{}",
                    size[0],
                    size[1]
                );
                ensure!(
                    [8, 16].contains(&chunk[16]) && [0, 2, 4, 6].contains(&chunk[17]),
                    "expected RGB or gray 8/16-bit PNG"
                );
                hash.update(&chunk[8..18]);
            }
            b"gAMA" | b"cHRM" | b"iCCP" | b"sRGB" | b"cICP" | b"sBIT" => hash.update(chunk),
            b"acTL" => bail!("animated PNG is not a single source frame"),
            b"IEND" => {
                ensure!(n == 0 && chunks.len() == 12, "invalid PNG end");
                return Ok(hash);
            }
            _ => {}
        }
        chunks = &chunks[12 + n..];
    }
}

pub fn verify(proof: &Frozen, frame: i32, data: &[u8]) -> Result<Receipt> {
    let mut pixels = png_hash(data, proof.size)?;
    let decoded = image::load_from_memory_with_format(data, image::ImageFormat::Png)?;
    let alpha = decoded.color().has_alpha();
    pixels.update(decoded.as_bytes());
    let rgba = decoded.into_rgba8();
    let stats = ba_imaging::compute_image_stats_from_pixels(
        rgba.width(),
        rgba.height(),
        rgba.as_raw(),
        if alpha {
            PngChannels::Rgba
        } else {
            PngChannels::Rgb
        },
    )
    .map_err(anyhow::Error::msg)?;
    Ok(Receipt {
        frame,
        key: proof.frame_key(frame)?,
        blob: sha256(data),
        pixels: format!("{:x}", pixels.finalize()),
        bytes: data.len() as u64,
        depth: data[24],
        alpha,
        stats,
    })
}

fn read_png(file: &Path) -> Result<Vec<u8>> {
    let mut src = File::open(file).with_context(|| format!("missing frame: {}", file.display()))?;
    let meta = src.metadata()?;
    ensure!(
        meta.is_file() && (1..=1 << 30).contains(&meta.len()),
        "empty or oversized PNG {}",
        file.display()
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    src.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

// Decode and durability are independent per file. Keep Blender on its actor;
// bound simultaneous working sets to about 256 MiB even at delivery raster.
fn parallel<T: Send>(proof: &Frozen, frames: &[i32], op: impl Fn(i32) -> T + Sync) -> Vec<T> {
    let pixels = u64::from(proof.size[0]) * u64::from(proof.size[1]);
    let width = ((16 << 20) / pixels.max(1)).clamp(1, 4) as usize;
    if frames.len() < 4 || width == 1 {
        return frames.iter().copied().map(op).collect();
    }
    std::thread::scope(|scope| {
        let jobs: Vec<_> = frames
            .chunks(frames.len().div_ceil(width))
            .map(|batch| scope.spawn(|| batch.iter().copied().map(&op).collect::<Vec<_>>()))
            .collect();
        jobs.into_iter()
            .flat_map(|job| job.join().expect("PNG worker panicked"))
            .collect()
    })
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn from_env() -> Option<Self> {
        std::env::var_os("BAKU_FRAME_STORE")
            .filter(|p| !p.is_empty())
            .map(Self::new)
    }

    pub fn blob(&self, receipt: &Receipt) -> Result<PathBuf> {
        ensure!(
            receipt.blob.len() == 64 && receipt.blob.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid blob ID"
        );
        Ok(self
            .root
            .join("blobs")
            .join(format!("{}.png", receipt.blob)))
    }

    fn receipt(&self, key: &str) -> PathBuf {
        self.root.join("frames").join(format!("{key}.json"))
    }

    /// Validate content even on a warm hit. No reliance on mtime, directory
    /// entries, filenames, a previous process' trust or symlink identity.
    fn hit(&self, proof: &Frozen, f: i32, path: &Path) -> Result<(Receipt, Vec<u8>)> {
        let receipt: Receipt = serde_json::from_slice(&fs::read(path)?)?;
        let bytes = read_png(&self.blob(&receipt)?)?;
        ensure!(
            receipt == verify(proof, f, &bytes)?,
            "stale receipt at frame {f}"
        );
        Ok((receipt, bytes))
    }

    /// `render` must write one numbered PNG per frame to the empty staging
    /// directory. Each accepted frame survives a failure in a later chunk.
    /// Lease the *take*, including across processes, for lookup through commit.
    /// This coalesces overlapping readers without unbounded per-frame lock sets.
    pub fn resolve(
        &self,
        proof: &Frozen,
        frames: &[i32],
        step: i32,
        chunk: usize,
        out: Option<&Path>,
        mut render: impl FnMut(&[i32], &Path) -> Result<()>,
    ) -> Result<(Manifest, Report)> {
        ensure!(
            !frames.is_empty()
                && step > 0
                && chunk > 0
                && frames.windows(2).all(|pair| pair[0] < pair[1]),
            "expected ordered unique frames, positive step and chunk size"
        );
        let id = key("take:v1", &(&proof.scene, &proof.renderer, proof.size))?;
        let _lease = lock(&self.root.join("leases").join(id))?;
        let mut report = Report {
            requested: frames.len(),
            ..Default::default()
        };
        let mut verified = BTreeMap::new();
        let mut missing = Vec::new();
        let hits = parallel(proof, frames, |f| -> Result<_> {
            let path = self.receipt(&proof.frame_key(f)?);
            match self.hit(proof, f, &path) {
                Ok((r, bytes)) => {
                    let copied = match out {
                        Some(dir) => materialize(dir, &r, &bytes)?,
                        None => false,
                    };
                    Ok((Some(r), copied))
                }
                Err(_) => Ok((None, path.exists())),
            }
        });
        for (&f, hit) in frames.iter().zip(hits) {
            match hit? {
                (Some(r), copied) => {
                    report.rematerialized += usize::from(copied);
                    verified.insert(f, r);
                    report.hit_verified += 1;
                }
                (None, rejected) => {
                    report.rejected += usize::from(rejected);
                    missing.push(f);
                }
            }
        }
        // Checkpoint every good file even when the renderer silently left
        // some empty. Give only those independent holes one fresh attempt.
        for attempt in 0..2 {
            let mut retry = Vec::new();
            for run in runs(&missing, step, chunk) {
                let dir = tempfile::Builder::new()
                    .prefix("render-")
                    .tempdir_in(&self.root)?;
                report.runs.push([run[0], run[run.len() - 1], step]);
                render(run, dir.path())?;
                report.rendered += run.len();
                let accepted = parallel(proof, run, |f| -> Result<Option<Receipt>> {
                    let data = read_png(&path(dir.path(), f))
                        .and_then(|bytes| Ok((verify(proof, f, &bytes)?, bytes)));
                    let (r, bytes) = match data {
                        Ok(data) => data,
                        Err(_) if attempt == 0 => return Ok(None),
                        Err(e) => {
                            return Err(e).with_context(|| {
                                format!("invalid rendered frame {f} after retry")
                            });
                        }
                    };
                    let blob = self.blob(&r)?;
                    if file_hash(&blob).ok().as_ref() != Some(&r.blob) {
                        atomic(&blob, &bytes)?;
                    }
                    json(&self.receipt(&r.key), &r)?;
                    if let Some(out) = out {
                        materialize(out, &r, &bytes)?;
                    }
                    Ok(Some(r))
                });
                for (&f, result) in run.iter().zip(accepted) {
                    if let Some(receipt) = result? {
                        verified.insert(f, receipt);
                    } else {
                        retry.push(f);
                        report.rejected += 1;
                    }
                }
            }
            if retry.is_empty() {
                break;
            }
            missing = retry;
        }
        let manifest = Manifest {
            frozen: proof.clone(),
            frames: verified.into_values().collect(),
        };
        if let Some(dir) = out {
            json(&dir.join("frame-report.json"), &report)?;
            json(&dir.join("frames.json"), &manifest)?;
        }
        Ok((manifest, report))
    }
}

fn materialize(dir: &Path, r: &Receipt, bytes: &[u8]) -> Result<bool> {
    let dst = path(dir, r.frame);
    if file_hash(&dst).ok().as_ref() == Some(&r.blob) {
        return Ok(false);
    }
    atomic(&dst, bytes)?;
    Ok(true)
}

/// Cold sequences use the same staging and validation boundary, but create
/// neither a store nor a scene snapshot. Even a previous valid user copy
/// cannot conceal a frame the current render failed to write.
pub fn render_once(
    out: &Path,
    size: Option<[u32; 2]>,
    frames: &[i32],
    step: i32,
    chunk: usize,
    mut render: impl FnMut(&[i32], &Path) -> Result<()>,
) -> Result<Vec<Receipt>> {
    let mut result = Vec::with_capacity(frames.len());
    for run in runs(frames, step, chunk) {
        let dir = tempfile::Builder::new().prefix("render-").tempdir_in(out)?;
        render(run, dir.path())?;
        for &f in run {
            let file = path(dir.path(), f);
            let bytes = read_png(&file)?;
            let expected = match size {
                Some(size) => size,
                None => {
                    let (w, h) = image::image_dimensions(&file)?;
                    [w, h]
                }
            };
            let proof = Frozen::new(expected, &(), &())?;
            let receipt =
                verify(&proof, f, &bytes).with_context(|| format!("invalid rendered frame {f}"))?;
            fs::rename(file, path(out, f))?;
            result.push(receipt);
        }
    }
    Ok(result)
}
