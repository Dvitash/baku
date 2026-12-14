//! Explicit offline cap for a dedicated BAKU_FRAME_STORE.
use anyhow::{Context, Result, ensure};

fn main() -> Result<()> {
    let store = ba_frames::Store::from_env()
        .context("set BAKU_FRAME_STORE to the dedicated frame cache")?;
    let mut args = std::env::args().skip(1);
    let limit = args.next().context("pass a byte limit")?.parse::<u64>()?;
    ensure!(args.next().is_none(), "expected one byte limit");
    println!("{} bytes retained", store.prune(limit)?);
    Ok(())
}
