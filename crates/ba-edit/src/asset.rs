//! Facts about one asset's immutable bytes: duration, keyframes, peak pyramid
//! and a paged thumbnail atlas. Everything is keyed by BLAKE3 content and kind
//! under the project's own `media/index/` tree, so a new ID over identical
//! bytes reuses one entry while an ID or a revision is never trusted.
use crate::{codec, color, evidence, mp4, project, sound, time::Rate};
use anyhow::{Context, Result, ensure};
use ba_frames::json;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Component, Path},
};
use tempfile::Builder;

const SCHEMA: &str = "baku.media-index/1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Music,
    Dialogue,
    Sfx,
    Ambience,
    Texture,
    Image,
    Video,
    Title,
    Reference,
}

impl MediaKind {
    fn slug(self) -> &'static str {
        match self {
            Self::Music => "music",
            Self::Dialogue => "dialogue",
            Self::Sfx => "sfx",
            Self::Ambience => "ambience",
            Self::Texture => "texture",
            Self::Image => "image",
            Self::Video => "video",
            Self::Title => "title",
            Self::Reference => "reference",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asset {
    pub kind: MediaKind,
    pub origin: String,
    pub blob: crate::Blob,
    pub revision: u64,
    pub duration_samples: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetIndex {
    pub id: String,
    pub revision: u64,
    pub hash: String,
    pub kind: MediaKind,
    pub bytes: u64,
    pub duration_samples: Option<u64>,
    pub keyframes: Vec<u32>,
    pub peak_levels: Vec<crate::evidence::PeakLevel>,
    pub thumbnail_pages: Vec<crate::evidence::ThumbPage>,
    pub directory: String,
}

/// The cached half of an index: independent of the asset ID and revision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    schema: String,
    kind: MediaKind,
    bytes: u64,
    duration_samples: Option<u64>,
    keyframes: Vec<u32>,
    peak_levels: Vec<crate::evidence::PeakLevel>,
    thumbnail_pages: Vec<crate::evidence::ThumbPage>,
}

impl crate::Project {
    /// Inspect one registered asset's bytes, or its cached facts.
    pub fn asset_index(&self, id: &str) -> Result<AssetIndex> {
        ensure!(!id.is_empty(), "asset ID must not be empty");
        let asset = self.asset(id)?;
        let hash = digest(&asset.blob.blake3)?;
        let source = self.check_blob(&asset.blob)?;
        ensure!(
            fs::metadata(&source)?.len() == asset.blob.bytes,
            "blob changed"
        );
        let directory = format!("media/index/{hash}/{}", asset.kind.slug());
        let dir = self.root.join(&directory);
        let evidence = match read(&dir, asset.kind, asset.blob.bytes)? {
            Some(cached) => cached,
            None => publish(&dir, asset.kind, &source, asset.blob.bytes)?,
        };
        Ok(AssetIndex {
            id: id.to_string(),
            revision: asset.revision,
            hash,
            kind: asset.kind,
            bytes: asset.blob.bytes,
            duration_samples: evidence.duration_samples,
            keyframes: evidence.keyframes,
            peak_levels: evidence.peak_levels,
            thumbnail_pages: evidence.thumbnail_pages,
            directory,
        })
    }
}

fn publish(dir: &Path, kind: MediaKind, source: &Path, bytes: u64) -> Result<Evidence> {
    let parent = dir.parent().context("missing parent")?;
    fs::create_dir_all(parent)?;
    let staging = Builder::new().prefix(".stage-").tempdir_in(parent)?;
    let evidence = Evidence::derive(staging.path(), kind, source, bytes)?;
    json(&staging.path().join("index.json"), &evidence)?;
    let staged = staging.keep();
    if let Err(error) = fs::rename(&staged, dir) {
        fs::remove_dir_all(&staged).ok();
        // A complete directory from another writer wins; never merge into it.
        return read(dir, kind, bytes)?.with_context(|| format!("publishing media index: {error}"));
    }
    Ok(evidence)
}

fn read(dir: &Path, kind: MediaKind, bytes: u64) -> Result<Option<Evidence>> {
    if !dir.try_exists()? {
        return Ok(None);
    }
    let evidence: Evidence = project::load(&dir.join("index.json"))?;
    ensure!(
        evidence.schema == SCHEMA && evidence.kind == kind && evidence.bytes == bytes,
        "media index {} does not match these bytes or kind",
        dir.display()
    );
    for page in &evidence.thumbnail_pages {
        ensure!(
            plain(&page.file),
            "media index page must be a bare filename"
        );
        ensure!(
            blake3::hash(&fs::read(dir.join(&page.file))?)
                .to_hex()
                .as_str()
                == page.blake3,
            "damaged media index page {}",
            page.file
        );
    }
    Ok(Some(evidence))
}

/// A BLAKE3 digest is 64 hex digits, and it names a directory.
fn digest(hash: &str) -> Result<String> {
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "blob hash is not BLAKE3 hex"
    );
    Ok(hash.to_ascii_lowercase())
}

fn plain(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
}

fn step(frames: u32) -> u32 {
    frames.div_ceil(evidence::ATLAS_TILES as u32).max(1)
}

impl Evidence {
    fn derive(dir: &Path, kind: MediaKind, source: &Path, bytes: u64) -> Result<Self> {
        let mut evidence = Self {
            schema: SCHEMA.to_string(),
            kind,
            bytes,
            duration_samples: None,
            keyframes: Vec::new(),
            peak_levels: Vec::new(),
            thumbnail_pages: Vec::new(),
        };
        match kind {
            // Opaque by contract: a generic `.bin` is never sniffed.
            MediaKind::Reference => {}
            MediaKind::Music | MediaKind::Dialogue | MediaKind::Sfx | MediaKind::Ambience => {
                let pcm = sound::decode_wave(&fs::read(source)?)?;
                evidence.duration_samples = Some(u64::try_from(pcm.len() / 2)?);
                evidence.peak_levels = evidence::peaks(&pcm)?;
            }
            MediaKind::Texture | MediaKind::Image | MediaKind::Title => {
                let picture = image::load_from_memory(&fs::read(source)?)?.to_rgb8();
                evidence.thumbnail_pages = evidence::atlas(dir, 1, 1, |_| Ok(picture.clone()))?;
            }
            MediaKind::Video => evidence.video(dir, source)?,
        }
        Ok(evidence)
    }

    /// Only our own faststart movie shape is decoded, and its AAC track is
    /// already the stereo 48 kHz PCM that the peaks describe.
    fn video(&mut self, dir: &Path, source: &Path) -> Result<()> {
        let timing = mp4::inspect(source)?;
        let spec = codec::Video {
            rate: Rate::new(timing.video_timescale, timing.frame_delta)?,
            size: timing.size,
            hdr: timing.codec == "hvc1",
            crf: 18,
        };
        let step = step(timing.frames);
        let mut atlas = evidence::Atlas::new(dir, step);
        let pcm = codec::decode(
            source,
            spec,
            timing.frames,
            usize::try_from(timing.audio_samples)?,
            |index, planes| {
                if index.is_multiple_of(step) {
                    let rgb = color::to_rgb(spec.size, planes, spec.hdr)?;
                    atlas.push(index, rgb)?;
                }
                Ok(())
            },
        )?;
        self.duration_samples = Some(u64::try_from(pcm.len() / 2)?);
        self.peak_levels = evidence::peaks(&pcm)?;
        self.keyframes = timing.keyframes;
        self.thumbnail_pages = atlas.finish()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_page_names_stay_inside_the_index() {
        assert!(digest(&"ab".repeat(32)).is_ok());
        assert!(digest("AB").is_err());
        assert!(digest(&format!("../{}", "a".repeat(61))).is_err());
        assert!(plain("thumbs-001.png") && !plain("../../etc/passwd"));
        assert_eq!((step(10), step(37), step(240)), (1, 2, 7));
    }
}
