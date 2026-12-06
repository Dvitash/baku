//! Pixel differences between two 8-bit renders of the same state, and how far they may differ.

use serde::Serialize;

/// How far two 8-bit renders of the same state may differ.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct PixelTolerance {
    /// Largest allowed per-channel difference (0..255).
    pub max: u8,
    /// Largest allowed share of pixels differing by more than 1/255 on some channel, in percent.
    pub pct_gt1: f64,
}

impl PixelTolerance {
    /// Bit for bit: Cycles CPU, Workbench, and any two renders from one process.
    pub const EXACT: PixelTolerance = PixelTolerance {
        max: 0,
        pct_gt1: 0.0,
    };

    /// Frames of one state rendered by different processes, where the engine is not bit-exact
    /// across them (EEVEE; Cycles on the GPU with GPU denoising). Stock Blender 5.3 orders lights by object address,
    /// which moves shadow tile-maps (docs/AGENT_GUIDE.md, worker pool "Pixels"): seven fresh
    /// stock renders of one multi-light file differed by up to 10/255, with at most 0.19% of
    /// pixels off by more than 1/255; this bound leaves a little headroom and still fails a
    /// visible change (a 30/255 shift, or a 2/255 shift over the frame).
    pub const CROSS_PROCESS: PixelTolerance = PixelTolerance {
        max: 12,
        pct_gt1: 0.5,
    };

    /// Whether `diff` is within this tolerance.
    pub fn allows(&self, diff: &PixelDiff) -> bool {
        diff.max <= self.max && diff.pct_gt1 <= self.pct_gt1
    }
}

/// The difference between two equally sized RGBA8 images.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct PixelDiff {
    /// Largest per-channel difference.
    pub max: u8,
    /// Share of pixels differing by more than 1/255 on some channel, in percent.
    pub pct_gt1: f64,
    /// First differing pixel: x, y, RGBA in `a`, RGBA in `b`.
    pub first: Option<(u32, u32, [u8; 4], [u8; 4])>,
}

/// Per-pixel difference of two RGBA8 buffers of the same size, `width` pixels wide; alpha is
/// compared only when `alpha`.
pub fn diff_rgba8(a: &[u8], b: &[u8], width: u32, alpha: bool) -> PixelDiff {
    assert_eq!(a.len(), b.len(), "images differ in size");
    let mut max = 0u8;
    let mut gt1 = 0usize;
    let mut first = None;
    let ch = if alpha { 4 } else { 3 };
    for (i, (p, q)) in a
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .enumerate()
    {
        let m = (0..ch).map(|c| p[c].abs_diff(q[c])).max().unwrap_or(0);
        if m > 0 && first.is_none() {
            let (x, y) = (i as u32 % width.max(1), i as u32 / width.max(1));
            first = Some((x, y, *p, *q));
        }
        max = max.max(m);
        if m > 1 {
            gt1 += 1;
        }
    }
    PixelDiff {
        max,
        pct_gt1: gt1 as f64 * 100.0 / (a.len() / 4).max(1) as f64,
        first,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grey(n: usize, v: u8) -> Vec<u8> {
        [v, v, v, 255].repeat(n)
    }

    #[test]
    fn identical_images_are_exact() {
        let a = grey(100, 90);
        let d = diff_rgba8(&a, &a, 10, true);
        assert_eq!((d.max, d.pct_gt1, d.first), (0, 0.0, None));
        assert!(PixelTolerance::EXACT.allows(&d));
    }

    #[test]
    fn eevee_cross_process_allows_stock_noise() {
        // Like stock-vs-stock: 1/255 on many pixels, a few pixels up to 10/255.
        let a = grey(10_000, 100);
        let mut b = a.clone();
        for px in b.as_chunks_mut::<4>().0.iter_mut().take(400) {
            px[0] += 1;
        }
        for px in b.as_chunks_mut::<4>().0.iter_mut().skip(1000).take(19) {
            px[1] += 10;
        }
        let d = diff_rgba8(&a, &b, 100, false);
        assert_eq!(d.max, 10);
        assert!(PixelTolerance::CROSS_PROCESS.allows(&d), "{d:?}");
        assert!(!PixelTolerance::EXACT.allows(&d));
        assert_eq!(
            d.first,
            Some((0, 0, [100, 100, 100, 255], [101, 100, 100, 255]))
        );
    }

    #[test]
    fn eevee_cross_process_fails_real_changes() {
        let a = grey(10_000, 100);
        // A 30/255 shift on a small region.
        let mut b = a.clone();
        for px in b.as_chunks_mut::<4>().0.iter_mut().take(10) {
            px[2] += 30;
        }
        assert!(!PixelTolerance::CROSS_PROCESS.allows(&diff_rgba8(&a, &b, 100, false)));
        // A 2/255 shift over the whole frame.
        let b = grey(10_000, 102);
        assert!(!PixelTolerance::CROSS_PROCESS.allows(&diff_rgba8(&a, &b, 100, false)));
        // Alpha counts only when asked.
        let mut b = a.clone();
        b[3] = 0;
        assert_eq!(diff_rgba8(&a, &b, 100, false).max, 0);
        assert_eq!(diff_rgba8(&a, &b, 100, true).max, 255);
    }
}
