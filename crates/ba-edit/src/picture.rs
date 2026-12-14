//! Backward compile the two sides of joins and retimes. Resolve *only* the
//! consumed set of source times, once per take. Segment identity never includes
//! the record offset, review metadata, file hint or current edit revision.
use crate::{
    Project, cache,
    codec::{self, Packets, Video},
    model::*,
    paint,
};
use anyhow::{Context, Result, ensure};
use ba_frames::{Frozen, Receipt, Report, key, sha256};
use image::{Rgb, RgbImage, imageops};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

pub type Renderer<'a> = dyn FnMut(&Frozen, &[i32], &Path) -> Result<()> + 'a;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Segment {
    pub at: Range,
    pub recipe: String,
    pub payload: String,
    pub encoded: bool,
}

pub(crate) struct Cut<'a> {
    project: &'a Project,
    // Plate paths must stay readable after lookup, through the last GOP.
    _store_read: Option<fs::File>,
    timeline: &'a Timeline,
    spans: Vec<Span>,
    plates: BTreeMap<String, BTreeMap<i32, Receipt>>,
    images: BTreeMap<String, crate::Blob>,
    pub sources: BTreeMap<String, Report>,
}

impl Profile {
    pub fn video(self, t: &Timeline) -> Video {
        let [w, h] = t.canvas;
        let size = if self == Self::Phone && w.min(h) > 720 {
            [w, h].map(|n| (n * 720 / w.min(h)) & !1)
        } else {
            [w, h]
        };
        Video {
            size,
            rate: t.rate,
            hdr: self == Self::Hdr10,
            crf: match self {
                Self::Sdr => 16,
                Self::Hdr10 => 18,
                Self::Phone => 22,
                Self::Web => 25,
            },
        }
    }
}

impl<'a> Cut<'a> {
    pub fn compile(
        project: &'a Project,
        t: &'a Timeline,
        render: &mut Renderer<'_>,
    ) -> Result<Self> {
        let spans = t.spans()?;
        let mut images = BTreeMap::new();
        let mut needed: BTreeMap<&str, BTreeSet<i32>> = BTreeMap::new();
        for s in &spans {
            for i in s.clip - usize::from(s.join)..=s.clip {
                let c = &t.clips[i];
                if let Source::Image { asset_hash, .. } = &t.selected(&c.shot)?.source
                    && !images.contains_key(asset_hash)
                {
                    let a: crate::Asset = project.get_page("media", asset_hash)?;
                    project.check_blob(&a.blob)?;
                    images.insert(asset_hash.clone(), a.blob);
                }
                if matches!(
                    t.selected(&c.shot)?.source,
                    Source::Solid { .. } | Source::Card { .. } | Source::Image { .. }
                ) {
                    continue;
                }
                let times = needed.entry(&c.shot).or_default();
                for f in s.at[0]..s.at[1] {
                    times.insert(c.source_at(f)?);
                }
            }
        }
        let mut plates = BTreeMap::new();
        let store_read = (!needed.is_empty())
            .then(|| project.store.pin())
            .transpose()?;
        let mut sources = BTreeMap::new();
        for (name, times) in needed {
            let times: Vec<_> = times.into_iter().collect();
            let take = t.selected(name)?;
            let reel = match &take.source {
                Source::Reel { index } => {
                    let reel: crate::reel::Reel = project.get_page("reels", index)?;
                    reel.validate(take.available, t.canvas)?;
                    Some(reel)
                }
                Source::Scene { .. } => None,
                _ => anyhow::bail!("unsealed source {name}"),
            };
            let frozen = match (&take.source, &reel) {
                (_, Some(r)) => &r.frozen,
                (Source::Scene { frozen }, _) => frozen,
                _ => unreachable!(),
            };
            let (ready, report) =
                project
                    .store
                    .resolve(frozen, &times, 1, 48, None, |frames, stage| {
                        let Some(ref reel) = reel else {
                            return render(frozen, frames, stage);
                        };
                        for &f in frames {
                            let entry = &reel.frames[&f];
                            let bytes = fs::read(project.check_blob(&entry.blob)?)?;
                            ensure!(
                                sha256(&bytes) == entry.receipt.blob,
                                "changed pinned frame {f}"
                            );
                            fs::write(ba_frames::path(stage, f), bytes)?;
                        }
                        Ok(())
                    })?;
            let mut map = BTreeMap::new();
            for r in ready.frames {
                if let Some(reel) = &reel {
                    ensure!(
                        r.pixels == reel.frames[&r.frame].receipt.pixels,
                        "pixel drift in {name} frame {}",
                        r.frame
                    );
                }
                map.insert(r.frame, r);
            }
            plates.insert(name.to_owned(), map);
            sources.insert(name.to_owned(), report);
        }
        Ok(Self {
            project,
            _store_read: store_read,
            timeline: t,
            spans,
            plates,
            images,
            sources,
        })
    }

    fn cell(&self, i: usize, f: u32) -> Result<Cell<'_>> {
        let clip = &self.timeline.clips[i];
        let source = clip.source_at(f)?;
        Ok(match &self.timeline.selected(&clip.shot)?.source {
            Source::Solid { rgb } => Cell::Solid(*rgb),
            Source::Image { asset_hash, .. } => Cell::Image(&self.images[asset_hash]),
            Source::Card {
                title,
                ink,
                background,
                blink,
            } => Cell::Card(
                title,
                *ink,
                *background,
                blink.map(|[a, b]| (a..b).contains(&source)),
            ),
            _ => Cell::Plate(&self.plates[&clip.shot][&source]),
        })
    }

    fn recipe(&self, s: Span, v: Video) -> Result<(String, Vec<String>)> {
        let mut ordered = Vec::new();
        for f in s.at[0]..s.at[1] {
            let mut hash = self.cell(s.clip, f)?.digest()?;
            if s.join {
                let t = self.timeline.clips[s.clip]
                    .transition
                    .context("missing join")?;
                hash = key(
                    "join:v1",
                    &(self.cell(s.clip - 1, f)?.digest()?, hash, t, f - s.at[0]),
                )?;
            }
            ordered.push(hash);
        }
        let id = key(
            "closed-gop:v2",
            &(
                codec::identity()?,
                self.timeline.canvas,
                self.timeline.grade,
                v,
                &ordered,
            ),
        )?;
        Ok((id, ordered))
    }

    fn image(&self, s: Span, frame: u32, v: Video) -> Result<RgbImage> {
        let draw = |idx| {
            self.cell(idx, frame)?
                .draw(self.project, self.timeline.canvas)
        };
        let mut img = draw(s.clip)?;
        if s.join {
            let tr = self.timeline.clips[s.clip]
                .transition
                .context("missing join")?;
            img = paint::transition(
                draw(s.clip - 1)?,
                img,
                tr.kind,
                frame - s.at[0],
                tr.left + tr.right,
            )?;
        }
        paint::grade(&mut img, self.timeline.grade);
        if v.size != self.timeline.canvas {
            img = imageops::resize(&img, v.size[0], v.size[1], imageops::FilterType::Triangle);
        }
        Ok(img)
    }

    pub fn playlist(&self, v: Video) -> Result<(Vec<Packets>, Vec<Segment>)> {
        let mut segments = Vec::new();
        let mut packets = Vec::new();
        for &s in &self.spans {
            let (recipe, pixels) = self.recipe(s, v)?;
            let count = (s.at[1] - s.at[0]) as usize;
            let video = cache::cached(&self.project.state, &recipe, || {
                codec::picture_holds(v, count, |i| {
                    if i > 0 && pixels[i] == pixels[i - 1] {
                        return Ok(None);
                    }
                    self.image(s, s.at[0] + i as u32, v).map(Some)
                })
            })?;
            ensure!(video.value.units.len() == count, "segment length mismatch");
            segments.push(Segment {
                at: s.at,
                recipe,
                payload: video.digest,
                encoded: !video.hit,
            });
            packets.push(video.value);
        }
        Ok((packets, segments))
    }
}

enum Cell<'a> {
    Image(&'a crate::Blob),
    Solid([u8; 3]),
    Card(&'a str, [u8; 3], [u8; 3], Option<bool>),
    Plate(&'a Receipt),
}

impl Cell<'_> {
    fn digest(&self) -> Result<String> {
        match self {
            Self::Image(blob) => key("image:v1", &blob.blake3),
            Self::Solid(rgb) => key("solid:v1", rgb),
            Self::Card(text, ink, bg, closed) => key("font8x8:v1", &(text, ink, bg, closed)),
            Self::Plate(r) => Ok(r.pixels.clone()),
        }
    }

    fn draw(self, p: &Project, size: [u32; 2]) -> Result<RgbImage> {
        match self {
            Self::Image(blob) => {
                let data = fs::read(p.media(&blob.path)?)?;
                ensure!(
                    blake3::hash(&data).to_hex().as_str() == blob.blake3,
                    "changed bin image"
                );
                let image = image::load_from_memory(&data)?;
                ensure!(
                    [image.width(), image.height()] == size,
                    "bin image raster differs from sequence"
                );
                Ok(paint::flatten(image.into_rgba8()))
            }
            Self::Solid(rgb) => Ok(RgbImage::from_pixel(size[0], size[1], Rgb(rgb))),
            Self::Card(text, ink, bg, closed) => paint::card(size, text, ink, bg, closed),
            Self::Plate(r) => {
                let data = fs::read(p.store.blob(r)?)?;
                ensure!(
                    sha256(&data) == r.blob,
                    "source frame changed during encode"
                );
                let decoded = image::load_from_memory_with_format(&data, image::ImageFormat::Png)?;
                if !r.alpha {
                    return Ok(decoded.into_rgb8());
                }
                Ok(paint::flatten(decoded.into_rgba8()))
            }
        }
    }
}
