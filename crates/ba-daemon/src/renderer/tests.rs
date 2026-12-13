//! Drive the real author, frame codec, renderer connection and exact scene
//! exporter on CPU. Only the process on the other side of the socket is fake.
use super::*;
use std::sync::atomic::AtomicBool;

fn next(s: &mut Stream) -> Request {
    read_frame(s).unwrap().unwrap()
}
fn ready(s: &mut Stream) {
    write_frame(s, &Message::Ready(json!({"enabled":true}))).unwrap()
}

fn peer() {
    let mut s = inherited().unwrap();
    assert!(matches!(next(&mut s), Request::Reserve));
    ready(&mut s);
    let Request::Execute(task, _) = next(&mut s) else {
        panic!("expected patch")
    };
    assert!(matches!(task.scene, Scene::Patch(_)));
    write_frame(&mut s, &Message::NeedBase).unwrap();
    let Request::Execute(task, _) = next(&mut s) else {
        panic!("expected resync")
    };
    let Scene::Exact { digest, .. } = task.scene else {
        panic!("expected exact copy")
    };
    let bytes = std::fs::read(task.scratch.join(".render.blend")).unwrap();
    assert_eq!(
        ba_commands::blend_digest::digest_blend(&bytes, &[])
            .unwrap()
            .global,
        digest
    );
    write_frame(
        &mut s,
        &Message::Progress(
            ProgressEvent {
                job_id: "local".into(),
                frame: 2,
                frames_done: 1,
                total_frames: 2,
                progress: 0.5,
                stage: "render".into(),
            },
            None,
        ),
    )
    .unwrap();
    let invalid = CommandError::new(ErrorCode::ValidationError, "bad camera");
    write_frame(
        &mut s,
        &Message::Rejected(invalid.to_body(), json!({"enabled":true})),
    )
    .unwrap();
    // The caller is still inside the operation's enclosing command.
    assert!(matches!(next(&mut s), Request::Idle));
    assert!(matches!(next(&mut s), Request::Reserve));
    ready(&mut s);
    let Request::Execute(task, _) = next(&mut s) else {
        panic!("expected reusable lane")
    };
    assert!(matches!(task.scene, Scene::Patch(_)));
    write_frame(
        &mut s,
        &Message::Done(json!({"device":"fake"}), json!({"enabled":true})),
    )
    .unwrap();
    assert!(matches!(next(&mut s), Request::Idle));
    assert!(matches!(next(&mut s), Request::Reserve));
    ready(&mut s);
    assert!(matches!(next(&mut s), Request::Execute(..)));
    let prefix = task.scratch.join("limited");
    let _held = ba_supervisor::Permit::acquire_with_prefix(1, &prefix).unwrap();
    let refused = ba_supervisor::Permit::acquire_until(1, &prefix, Instant::now()).unwrap_err();
    write_frame(&mut s, &Message::Failed(admission_error(refused).to_body())).unwrap();
    assert!(matches!(next(&mut s), Request::Idle));
    // Unexpected out-of-order answer: the author must discard this connection.
    assert!(matches!(next(&mut s), Request::Reserve));
    write_frame(&mut s, &Message::NeedBase).unwrap();
}

#[test]
fn resync_progress_rejection_and_capacity_cross_the_private_protocol() {
    use ba_commands::render_executor;
    // This entry exists only in the unit-test binary, never in ba-daemon.
    if std::env::var_os("RENDER_PROTOCOL_PEER").is_some() {
        return peer();
    }
    const NAME: &str = "resync_progress_rejection_and_capacity_cross_the_private_protocol";
    // Other daemon unit tests deliberately set process-wide STOPPING.
    // Give the real Blender author its own process just like production.
    if std::env::var_os("RENDER_PROTOCOL_AUTHOR").is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .env("RENDER_PROTOCOL_AUTHOR", "1")
            .arg(NAME)
            .arg("--nocapture")
            .status()
            .unwrap();
        assert!(status.success(), "renderer protocol author: {status}");
        return;
    }
    blender_sys::shared_engine(|eng| {
        eng.file_reset(32, 32, 1, 24).unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.env("RENDER_PROTOCOL_PEER", "1")
            .arg(NAME)
            .arg("--nocapture")
            .stdout(Stdio::null());
        let lane = Lane::spawn(cmd).unwrap();
        let mut local = Local::new(&Default::default());
        local.lane = Some(lane);
        render_executor::install(Some(Box::new(local)));
        let mut state = SessionState::new("protocol");
        state.mirror.acknowledge();
        let cfg = &mut BaConfig::default();
        let specs = SpecRegistry::load_all();
        let handlers = HandlerRegistry::new();
        let progress = Arc::new(AtomicBool::new(false));
        let seen = progress.clone();
        let job = Arc::new(jobs::JobScope::new(
            "author",
            Arc::new(AtomicBool::new(false)),
            move |e| {
                if e.frames_done == 1 && e.total_frames == 2 {
                    seen.store(true, Ordering::SeqCst)
                }
            },
        ));
        let run = |state: &mut SessionState, cfg: &mut BaConfig| {
            handlers.dispatch(
                "render.frame",
                &json!({"engine":"BLENDER_EEVEE"}),
                eng,
                state,
                cfg,
                &specs,
            )
        };
        let err = jobs::with_job_scope(job, || run(&mut state, cfg)).unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationError, "{err:?}");
        assert!(state.mirror.active() && progress.load(Ordering::SeqCst));
        assert!(!state.scratch_dir.join(".render.blend").exists());
        assert_eq!(run(&mut state, cfg).unwrap()["device"], "fake");
        let err = run(&mut state, cfg).unwrap_err();
        assert_eq!(err.code, ErrorCode::SessionCapacity, "{err:?}");
        assert!(err.code.is_retryable());
        assert!(!state.mirror.active());
        assert!(
            render_executor::probe(cfg)
                .unwrap_err()
                .message
                .contains("unexpected reservation")
        );
        assert!(gpu::state(true, false)["worker_pid"].is_null());
        render_executor::install(None);
    });
}

/// An unchanged queue position and a single long frame are silent from
/// Blender's point of view. Exercise the actual writer and reader across
/// several silence limits, then prove a silent peer really does time out.
#[test]
fn a_live_but_silent_render_is_not_a_hung_connection() {
    const NAME: &str = "a_live_but_silent_render_is_not_a_hung_connection";
    const LIMIT: Duration = Duration::from_millis(350);
    match std::env::var("RENDER_TEST_ROLE").as_deref() {
        Ok("peer") => {
            let mut s = inherited().unwrap();
            let (out, writer) =
                Output::start(&s, Arc::new(AtomicBool::new(false)), LIMIT / 8).unwrap();
            assert!(matches!(next(&mut s), Request::Reserve));
            out.send(Message::Ready(json!({"enabled":true}))).unwrap();
            for queued in [true, false] {
                assert!(matches!(next(&mut s), Request::Reserve));
                out.working().unwrap();
                if queued {
                    let event = ProgressEvent {
                        job_id: "job".into(),
                        frame: 0,
                        frames_done: 0,
                        total_frames: 1,
                        progress: 0.,
                        stage: "gpu_wait".into(),
                    };
                    out.send(Message::Progress(event, Some(json!({"position":1}))))
                        .unwrap();
                }
                // A bounded, blocked operation, no renderer progress.
                let (_tx, gate) = std::sync::mpsc::channel::<()>();
                assert!(matches!(
                    gate.recv_timeout(2 * LIMIT),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ));
                out.send(Message::Done(json!(queued), json!({}))).unwrap();
            }
            drop(writer);
            // Keep the connection open but stop sending anything.
            let _: Result<Option<Request>, _> = read_frame(&mut s);
        }
        Ok("author") => {
            let mut peer = Command::new(std::env::current_exe().unwrap());
            peer.arg(NAME)
                .env("RENDER_TEST_ROLE", "peer")
                .stdout(Stdio::null());
            let mut lane = Lane::spawn(peer).unwrap();
            assert!(matches!(lane.call(Request::Reserve), Ok(Message::Ready(_))));
            lane.timeout = LIMIT;
            for queued in [true, false] {
                assert!(matches!(lane.call(Request::Reserve),Ok(Message::Done(v,_)) if v==queued));
            }
            assert!(matches!(lane.receive(),Err(e) if e.code==ErrorCode::Timeout));
        }
        _ => {
            let status = Command::new(std::env::current_exe().unwrap())
                .arg(NAME)
                .env("RENDER_TEST_ROLE", "author")
                .arg("--nocapture")
                .status()
                .unwrap();
            assert!(status.success());
        }
    }
}
