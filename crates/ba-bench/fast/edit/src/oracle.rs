//! Test-only ISO BMFF oracle for our small generated files. Follow stsc, stco
//! and stsz into mdat; two equal receipts don't prove we copied packet bytes.
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

pub struct Movie {
    pub video: Vec<Vec<u8>>,
    pub audio: Vec<Vec<u8>>,
    pub samples: u32,
}

fn read(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}

fn children<'a>(mut b: &'a [u8], tag: &[u8; 4]) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let n = read(b, 0) as usize;
        assert!(n >= 8 && n <= b.len());
        if &b[4..8] == tag {
            out.push(&b[8..n]);
        }
        b = &b[n..];
    }
    out
}
fn one<'a>(b: &'a [u8], tag: &[u8; 4]) -> &'a [u8] {
    children(b, tag)[0]
}

fn samples(data: &[u8], trak: &[u8]) -> Vec<Vec<u8>> {
    let s = one(one(one(trak, b"mdia"), b"minf"), b"stbl");
    let chunks = one(s, b"stco");
    let map = one(s, b"stsc");
    let sizes = one(s, b"stsz");
    let mut packets = Vec::new();
    let mut row = 0;
    for i in 0..read(chunks, 4) as usize {
        if row + 1 < read(map, 4) as usize && read(map, 8 + (row + 1) * 12) as usize == i + 1 {
            row += 1;
        }
        let mut at = read(chunks, 8 + i * 4) as usize;
        for _ in 0..read(map, 12 + 12 * row) {
            let size = match read(sizes, 4) {
                0 => read(sizes, 12 + packets.len() * 4),
                x => x,
            } as usize;
            packets.push(data[at..at + size].to_vec());
            at += size;
        }
    }
    assert_eq!(packets.len(), read(sizes, 8) as usize);
    packets
}

pub fn inspect(path: &Path) -> Result<Movie> {
    let data = fs::read(path)?;
    let moov = one(&data, b"moov");
    ensure!(read(one(moov, b"mvhd"), 12) == 48000, "movie clock");
    let tracks = children(moov, b"trak");
    let track = |name| {
        tracks
            .iter()
            .find(|t| &one(one(t, b"mdia"), b"hdlr")[8..12] == name)
            .context("missing track")
    };
    let sound = track(b"soun")?;
    let edit = one(one(sound, b"edts"), b"elst");
    ensure!(
        edit[0] == 0 && read(edit, 4) == 1 && read(edit, 12) == 1024 && read(edit, 16) == 65536,
        "AAC edit or priming"
    );
    Ok(Movie {
        samples: read(edit, 8),
        video: samples(&data, track(b"vide")?),
        audio: samples(&data, sound),
    })
}
