//! Blender runs once per process: engines created at the same time are serialised and all but
//! one are refused, a second engine while one is live is refused, and none can follow a
//! shutdown. Each refusal is BA_ERR_INVALID_STATE instead of a crash inside Blender's init.
//! GPU-free; one #[test] because it owns the process's only engine.

use blender_sys::{BA_ERR_INVALID_STATE, BlenderEngine};
use std::sync::{Arc, Barrier};

#[test]
fn one_engine_per_process_and_none_after_shutdown() {
    let threads = 4;
    let start = Arc::new(Barrier::new(threads));
    let refused_all = Arc::new(Barrier::new(threads));
    let workers: Vec<_> = (0..threads)
        .map(|_| {
            let (start, refused_all) = (Arc::clone(&start), Arc::clone(&refused_all));
            std::thread::spawn(move || {
                start.wait();
                let engine = BlenderEngine::init_default(false);
                // The winner keeps its engine live until every other thread was refused.
                refused_all.wait();
                match engine {
                    Ok(engine) => {
                        engine.file_reset(64, 64, 1, 24).expect("file_reset");
                        let again = BlenderEngine::init_default(false).err().expect("second");
                        assert_eq!(again.code, BA_ERR_INVALID_STATE, "{again}");
                        assert!(again.message.contains("already live"), "{again}");
                        None
                    }
                    Err(error) => Some(error),
                }
            })
        })
        .collect();
    let refusals: Vec<_> = workers
        .into_iter()
        .filter_map(|worker| worker.join().expect("worker"))
        .collect();
    assert_eq!(refusals.len(), threads - 1, "exactly one engine comes up");
    for error in &refusals {
        assert_eq!(error.code, BA_ERR_INVALID_STATE, "{error}");
        assert!(error.message.contains("already live"), "{error}");
    }

    let after = BlenderEngine::init_default(false)
        .err()
        .expect("after shutdown");
    assert_eq!(after.code, BA_ERR_INVALID_STATE, "{after}");
    assert!(after.message.contains("shut Blender down"), "{after}");
}
