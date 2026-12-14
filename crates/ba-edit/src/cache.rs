//! Derivative cache. The envelope binds payload *and* recipe, so a swapped
//! block is a miss even when it has a valid digest for a different key.
use crate::codec::Packets;
use anyhow::{Context, Result, ensure};
use ba_frames::{key, sha256};
use std::{fs, io::Write, path::Path};

pub struct Artifact<T> {
    pub value: T,
    pub digest: String,
    pub hit: bool,
}

pub trait Payload: Sized {
    fn pack(&self) -> Result<Vec<u8>>;
    fn unpack(bytes: &[u8]) -> Result<Self>;
}

pub fn cached<T: Payload>(
    root: &Path,
    id: &str,
    make: impl FnOnce() -> Result<T>,
) -> Result<Artifact<T>> {
    let file = root.join("objects").join(id);
    let signature = |hash: &str| key("cache:v1", &(id, hash));
    if let Ok(data) = fs::read(&file)
        && let Some((proof, payload)) = data.split_at_checked(64)
    {
        let digest = sha256(payload);
        if proof == signature(&digest)?.as_bytes()
            && let Ok(value) = T::unpack(payload)
        {
            return Ok(Artifact {
                value,
                digest,
                hit: true,
            });
        }
    }
    let value = make()?;
    let payload = value.pack()?;
    let digest = sha256(&payload);
    // Disposable derived bytes, not originals or history: publish atomically
    // without imposing a device flush for every half-second. Any power-loss
    // damage is detected by the recipe + payload signature on the next read.
    let dir = root.join("objects");
    fs::create_dir_all(&dir)?;
    let mut stage = tempfile::NamedTempFile::new_in(&dir)?;
    stage.write_all(signature(&digest)?.as_bytes())?;
    stage.write_all(&payload)?;
    stage.persist(file)?;
    Ok(Artifact {
        value,
        digest,
        hit: false,
    })
}

pub fn append(dst: &mut Vec<u8>, block: &[u8]) -> Result<()> {
    dst.extend(u32::try_from(block.len())?.to_le_bytes());
    dst.extend_from_slice(block);
    Ok(())
}

pub fn take<'a>(src: &mut &'a [u8]) -> Result<&'a [u8]> {
    let (count, data) = src.split_at_checked(4).context("missing block length")?;
    let (block, rest) = data
        .split_at_checked(u32::from_le_bytes(count.try_into()?) as usize)
        .context("truncated block")?;
    *src = rest;
    Ok(block)
}

impl Payload for Packets {
    fn pack(&self) -> Result<Vec<u8>> {
        let mut out = self.priming.to_le_bytes().to_vec();
        append(&mut out, &self.header)?;
        for unit in &self.units {
            append(&mut out, unit)?;
        }
        Ok(out)
    }
    fn unpack(bytes: &[u8]) -> Result<Self> {
        let (delay, mut payload) = bytes.split_at_checked(4).context("missing codec header")?;
        let priming = i32::from_le_bytes(delay.try_into()?);
        let header = take(&mut payload)?.to_vec();
        let mut units = Vec::new();
        while !payload.is_empty() {
            let unit = take(&mut payload)?;
            ensure!(!unit.is_empty(), "empty packet");
            units.push(unit.to_vec());
        }
        Ok(Self {
            priming,
            header,
            units,
        })
    }
}
