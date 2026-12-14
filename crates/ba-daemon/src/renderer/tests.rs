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
/// One frame from the renderer. Waiting first only turns a broken heartbeat
/// policy into a failed test instead of a hung gate: nothing measures the wait
/// and nothing asserts its duration.
fn frame(s: &mut Stream) -> Message {
    const WAIT_MS: i32 = 60_000;
    assert!(readable(s, WAIT_MS).unwrap(), "renderer went silent");
    read_frame(s).unwrap().unwrap()
}
/// A lane with a request in flight that makes no progress sends nothing but
/// heartbeats, so waiting for one is waiting for a frame that must arrive.
fn heartbeat(s: &mut Stream) {
    assert!(matches!(frame(s), Message::Heartbeat))
}
/// The next frame that answers, skipping the heartbeats before it.
fn answer(s: &mut Stream) -> Message {
    loop {
        match frame(s) {
            Message::Heartbeat => continue,
            msg => return msg,
        }
    }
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
    // A cached frame precedes the remaining write. The private plan
    // must not appear as an answer or as an extra public progress event.
    write_frame(
        &mut s,
        &Message::Progress(
            ProgressEvent::new(
                "local",
                5,
                1,
                2,
                ba_commands::handlers::render::CACHE_HIT_STAGE,
            ),
            None,
        ),
    )
    .unwrap();
    write_frame(&mut s, &Message::FramePlan(vec![2])).unwrap();
    write_frame(
        &mut s,
        &Message::Progress(
            ProgressEvent {
                job_id: "local".into(),
                frame: 2,
                frames_done: 2,
                total_frames: 2,
                progress: 1.,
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
        let progress = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = progress.clone();
        let job = Arc::new(jobs::JobScope::new(
            "author",
            Arc::new(AtomicBool::new(false)),
            move |e| {
                seen.lock()
                    .unwrap()
                    .push((e.stage, e.frame, e.frames_done, e.total_frames));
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
        assert!(state.mirror.active());
        assert_eq!(
            *progress.lock().unwrap(),
            [("cache_hit".into(), 5, 1, 2), ("render".into(), 2, 2, 2)]
        );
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

/// A live lane is silent from Blender's side while it reserves, waits behind
/// another render or works on one long sample. Drive the real writer and the
/// real reader over the private socket through each of those states, then
/// prove that genuine silence is what the reader gives up on. No sleep and no
/// wall-clock assertion: every wait is for a frame that must arrive, and the
/// limit is dropped to zero only once the peer is known to have stopped.
#[test]
fn a_live_but_silent_render_is_not_a_hung_connection() {
    const NAME: &str = "a_live_but_silent_render_is_not_a_hung_connection";
    // Prompt heartbeats, so a wait is short; nothing asserts on their timing.
    const INTERVAL: Duration = Duration::from_millis(1);
    match std::env::var("RENDER_TEST_ROLE").as_deref() {
        Ok("peer") => {
            let mut s = inherited().unwrap();
            let (out, writer) =
                Output::start(&s, Arc::new(AtomicBool::new(false)), INTERVAL).unwrap();
            // Reserving, before any answer: the writer is active from startup.
            assert!(matches!(next(&mut s), Request::Reserve));
            // The author sends its next request only after a heartbeat, so
            // nothing may be written in between.
            assert!(matches!(next(&mut s), Request::Reserve));
            out.send(Message::Ready(json!({"enabled":true}))).unwrap();
            // One long sample on that request, with no renderer progress.
            out.working().unwrap();
            assert!(matches!(next(&mut s), Request::Reserve));
            // Queued behind another render: the position does not change.
            out.send(Message::Progress(
                ProgressEvent {
                    job_id: "job".into(),
                    frame: 0,
                    frames_done: 0,
                    total_frames: 1,
                    progress: 0.,
                    stage: "gpu_wait".into(),
                },
                Some(json!({"position":1})),
            ))
            .unwrap();
            assert!(matches!(next(&mut s), Request::Reserve));
            out.send(Message::Done(
                json!({"device":"fake"}),
                json!({"enabled":true}),
            ))
            .unwrap();
            // Stop heartbeating but keep the connection open: silence, not exit.
            drop(writer);
            let _: Result<Option<Request>, _> = read_frame(&mut s);
        }
        Ok("author") => {
            let mut peer = Command::new(std::env::current_exe().unwrap());
            peer.arg(NAME)
                .env("RENDER_TEST_ROLE", "peer")
                .stdout(Stdio::null());
            let mut lane = Lane::spawn(peer).unwrap();
            // Reserved but unanswered: only a heartbeat may arrive.
            write_frame(&mut lane.socket, &Request::Reserve).unwrap();
            heartbeat(&mut lane.socket);
            write_frame(&mut lane.socket, &Request::Reserve).unwrap();
            assert!(matches!(lane.receive(), Ok(Message::Ready(_))));
            // Working on a long frame, with no progress of its own.
            heartbeat(&mut lane.socket);
            write_frame(&mut lane.socket, &Request::Reserve).unwrap();
            // Queued: an unchanged position, still no progress.
            assert!(matches!(answer(&mut lane.socket), Message::Progress(..)));
            heartbeat(&mut lane.socket);
            write_frame(&mut lane.socket, &Request::Reserve).unwrap();
            assert!(matches!(lane.receive(), Ok(Message::Done(..))));
            // The peer never writes again, so a zero limit is already exceeded
            // by the silence on the wire; no clock is involved.
            lane.timeout = Duration::ZERO;
            assert!(matches!(lane.receive(), Err(e) if e.code == ErrorCode::Timeout));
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
