//! Exercise the on-disk protocol through independent Store handles.
use anyhow::{Result, bail};
use ba_frames::{Frozen, Store, path, runs, verify};
use image::{Rgb, RgbImage};
use std::{
    fs,
    path::Path,
    sync::{Barrier, Mutex},
};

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
fn overlapping_callers_have_one_producer_per_key() {
    let root = tempfile::tempdir().unwrap();
    let produced = Mutex::new(Vec::new());
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        let call = |start| {
            barrier.wait();
            let frames: Vec<_> = (start..start + 12).collect();
            let (ready, _) = Store::new(root.path())
                .resolve(&frozen(), &frames, 1, 10, None, |run, dir| {
                    produced.lock().unwrap().extend_from_slice(run);
                    render(run, dir)
                })
                .unwrap();
            for r in ready.frames {
                assert_eq!(r, verify(&frozen(), r.frame, &png(r.frame)).unwrap());
            }
        };
        scope.spawn(move || call(1));
        scope.spawn(move || call(5));
    });
    let mut got = produced.into_inner().unwrap();
    got.sort_unstable();
    assert_eq!(got, (1..=16).collect::<Vec<_>>());
}

#[test]
fn interrupted_take_resumes_from_last_verified_run() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Store::new(root.path());
    let frames: Vec<_> = (1..=50).collect();
    let attempt = store.resolve(&frozen(), &frames, 1, 17, None, |run, dir| {
        render(run, dir)?;
        if run[0] == 18 {
            bail!("interrupted")
        }
        Ok(())
    });
    assert!(attempt.is_err());
    let (_, report) = store.resolve(&frozen(), &frames, 1, 50, None, render)?;
    assert_eq!((report.hit_verified, report.rendered), (17, 33));
    assert_eq!(report.runs, [[18, 50, 1]]);
    Ok(())
}

#[test]
fn sparse_phase_and_local_influence() -> Result<()> {
    let chunks: Vec<_> = runs(&[1, 3, 7, 9, 11], 2, 64).collect();
    assert_eq!(chunks, [&[1, 3][..], &[7, 9, 11]]);
    let root = tempfile::tempdir()?;
    let store = Store::new(root.path());
    let frames = [-3, -1, 1, 5, 7];
    let mut proof = frozen();
    store.resolve(&proof, &[-1], 1, 1, None, render)?;
    let (old, report) = store.resolve(&proof, &frames, 2, 8, None, render)?;
    assert_eq!(report.runs, [[-3, -3, 2], [1, 1, 2], [5, 7, 2]]);
    proof.mapped.insert(1, "new plate".into());
    let (new, report) = store.resolve(&proof, &frames, 2, 8, None, render)?;
    assert_eq!(report.runs, [[1, 1, 2]]);
    assert_ne!(old.frames[2].key, new.frames[2].key);
    assert_eq!(old.frames[2].pixels, new.frames[2].pixels);
    Ok(())
}

#[test]
fn stale_and_corrupt_data_never_count_as_hits() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Store::new(root.path());
    let frames = [1, 2, 3, 4, 5, 6];
    let resolve = || store.resolve(&frozen(), &frames, 1, 10, None, render);
    let (initial, _) = resolve()?;
    let r = &initial.frames;
    let mut a = png(1);
    a.truncate(a.len() - 12); // full IDAT, no IEND
    fs::write(store.blob(&r[0])?, a)?;
    let mut b = png(2);
    *b.last_mut().unwrap() ^= 1;
    fs::write(store.blob(&r[1])?, b)?;
    let c = png(9);
    assert_eq!(c.len() as u64, r[2].bytes);
    fs::write(store.blob(&r[2])?, c)?;
    let entry = root.path().join(format!("frames/{}.json", r[4].key));
    fs::write(entry, serde_json::to_vec(&r[3])?)?;
    let (ready, report) = resolve()?;
    assert_eq!(report.runs, [[1, 3, 1], [5, 5, 1]]);
    assert_eq!(report.rejected, 4);
    assert_eq!(&ready.frames, r);
    let invalid = Frozen::new([8, 8], &"toy", &"cpu")?;
    assert!(verify(&invalid, 1, &png(1)).is_err());
    Ok(())
}

#[test]
fn a_partial_native_success_cannot_publish_holes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Store::new(root.path());
    let mut attempts = Vec::new();
    let frames = [1, 2, 3, 4, 5];
    let (m, r) = store.resolve(&frozen(), &frames, 1, 5, None, |run, stage| {
        attempts.push(run.to_vec());
        render(run, stage)?;
        if attempts.len() == 1 {
            for f in [1, 2, 5] {
                fs::write(path(stage, f), [])?;
            }
        }
        Ok(())
    })?;
    assert_eq!(attempts, vec![frames.to_vec(), vec![1, 2], vec![5]]);
    assert_eq!((m.frames.len(), r.rejected), (5, 3));
    let output = root.path().join("out");
    assert!(
        store
            .resolve(&frozen(), &[6], 1, 5, Some(&output), |_, _| Ok(()))
            .is_err()
    );
    assert!(!output.join("frames.json").exists());
    Ok(())
}

#[test]
fn cold_output_cannot_hide_an_empty_write() -> Result<()> {
    let root = tempfile::tempdir()?;
    render(&[1, 2], root.path())?;
    let result = ba_frames::render_once(root.path(), Some([8, 6]), &[1, 2], 1, 2, |_, dir| {
        render(&[1], dir)?;
        fs::write(path(dir, 2), [])?;
        Ok(())
    });
    assert!(result.is_err());
    Ok(())
}
