//! Independent edit oracles shared by PBT and the in-process state machine.
//! The small packet reader belongs to the benchmark, not the editor.
#[path = "../../../crates/ba-bench/fast/edit/src/oracle.rs"]
mod packets;

use ba_edit::codec::{self, Video};
use image::{Rgb, RgbImage};
use std::path::Path;

pub const SIZE: [u32; 2] = [96, 64];

pub fn bars(id: u8) -> RgbImage {
    RgbImage::from_fn(SIZE[0], SIZE[1], |x, _| {
        Rgb([if id & (1 << (x / 12)) == 0 { 0 } else { 255 }; 3])
    })
}

/// Round once at the absolute boundary, without calling Rate::sample.
pub fn samples(n: usize, num: u32, den: u32) -> usize {
    let numerator = n as u128 * 48_000 * u128::from(den);
    ((2 * numerator + u128::from(num)) / (2 * u128::from(num))) as usize
}

pub fn check_movie(rule: &str, path: &Path, v: Video, ids: &[u8]) -> Vec<f32> {
    let n = samples(ids.len(), v.rate.num, v.rate.den);
    let table = packets::inspect(path).unwrap();
    assert_eq!(table.samples as usize, n, "{rule}: AAC edit");
    assert_eq!(
        table.audio.len(),
        n.div_ceil(1024) + 1,
        "{rule}: priming/padding"
    );
    assert_eq!(table.video.len(), ids.len(), "{rule}: sample table");
    let mut decoded = Vec::new();
    let sound = codec::decode(path, v, ids.len() as u32, n, |i, [y, _, _]| {
        assert_eq!(decoded.len(), i as usize, "{rule}: presentation order");
        let mut id = 0;
        for bit in 0..8 {
            let at = 32 * SIZE[0] as usize + bit * 12 + 6;
            let luma = if v.hdr {
                u16::from_le_bytes([y[2 * at], y[2 * at + 1]]) / 4
            } else {
                u16::from(y[at])
            };
            assert!(
                !(48..=115).contains(&luma),
                "{rule}: ambiguous bar on frame {i}"
            );
            if luma > 115 {
                id |= 1 << bit;
            }
        }
        decoded.push(id);
        Ok(())
    })
    .unwrap();
    assert_eq!(decoded, ids, "{rule}: decoded frame IDs");
    assert_eq!(sound.len(), 2 * n, "{rule}: stereo presentation length");
    assert!(sound.iter().all(|s| s.is_finite()), "{rule}: nonfinite AAC");
    sound
}

pub fn wave(path: &Path, amplitude: f32, n: u32) {
    let mut f = hound::WavWriter::create(
        path,
        hound::WavSpec {
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
            channels: 1,
            sample_rate: 48_000,
        },
    )
    .unwrap();
    for _ in 0..n {
        f.write_sample(amplitude).unwrap();
    }
    f.finalize().unwrap();
}
