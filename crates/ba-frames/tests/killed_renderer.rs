//! A renderer killed mid-stage leaves no live lease and no visible frames. It re-runs this binary
//! as the renderer, so it lives in a binary of its own: between fork and exec a child holds copies
//! of every open file of the process, the flock leases of other tests' stores included, and a
//! store test running beside it could find its own just-released lease still held.
use anyhow::Result;
use ba_frames::{Frozen, Store, path};
use image::{Rgb, RgbImage};
use std::{fs, path::Path};

fn png(frame: i32) -> Vec<u8> {
    ba_imaging::encode_png_rgb8(&RgbImage::from_pixel(8, 6, Rgb([frame as u8, 0, 0]))).unwrap()
}
fn render(frames: &[i32], out: &Path) -> Result<()> {
    for &f in frames {
        fs::write(path(out, f), png(f))?;
    }
    Ok(())
}
fn frozen() -> Frozen {
    Frozen::new([8, 6], &"toy", &"CPU").unwrap()
}

#[test]
fn a_killed_renderer_leaves_no_live_lease_or_visible_frames() -> Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Command, Stdio};
    const ROOT: &str = "BA_TEST_INTERRUPTED_FRAME_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = Path::new(&root);
        let render = |frames: &[i32], stage: &Path| -> Result<()> {
            render(frames, stage)?;
            println!("stage ready");
            std::io::stdout().flush()?;
            std::io::stdin().read_exact(&mut [0])?;
            unreachable!();
        };
        if std::env::var_os("BA_TEST_CACHED_STAGE").is_some() {
            Store::new(root).resolve(&frozen(), &[1], 1, 1, None, render)?;
        } else {
            ba_frames::render_once(root, Some([8, 6]), &[1], 1, 1, render)?;
        }
        unreachable!();
    }
    for cached in [false, true] {
        let root = tempfile::tempdir()?;
        let mut cmd = Command::new(std::env::current_exe()?);
        if cached {
            cmd.env("BA_TEST_CACHED_STAGE", "1");
        }
        let mut child = cmd
            .env(ROOT, root.path())
            .args([
                "--exact",
                "a_killed_renderer_leaves_no_live_lease_or_visible_frames",
                "--nocapture",
            ])
            .stdout(Stdio::piped())
            .stdin(Stdio::piped())
            .spawn()?;
        let ready = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .any(|line| line.unwrap().contains("stage ready"));
        assert!(ready);
        let stages = || {
            fs::read_dir(root.path())
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(".ba-render-"))
                .count()
        };
        ba_frames::sweep(root.path());
        assert_eq!(stages(), 1, "removed a live producer");
        child.kill()?;
        child.wait()?;
        ba_frames::sweep(root.path());
        assert_eq!(stages(), 0, "left killed renderer output");
        assert!(!path(root.path(), 1).exists());
    }
    Ok(())
}
