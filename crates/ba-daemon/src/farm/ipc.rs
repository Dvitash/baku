//! Local, owner-only broker boundary. The actor streams an exact copy and
//! receives bytes by ordinal. Neither endpoint accepts user output paths.
use anyhow::{Context, Result, bail, ensure};
use ba_commands::handlers::jobs;
use ba_farm::{
    Hash, Id, MAX_IMAGE, MAX_SCENE, Unit,
    broker::{Event, Home, RunHandle},
};
use ba_protocol::{
    CommandError, ErrorCode,
    farm::{FarmClient, Outcome, RenderLane, RunSpec},
    read_frame_with_limit,
    transport::{self, Stream},
    write_frame_with_limit,
};
use ba_supervisor::{durable, farm};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs,
    io::{Read, Write},
    net::Shutdown,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::Semaphore};

const REQUEST_LIMIT: usize = 1 << 20;
const INITIAL: Duration = Duration::from_secs(10);
const RENDER: Duration = Duration::from_secs(620);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Open {
    Start {
        spec: RunSpec,
        generation: Id,
        bytes: u64,
    },
    LocalOnly {
        reason: String,
    },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Local,
    Upload,
    Render {
        attempt: Id,
        unit: Unit,
    },
    Verified {
        unit: Unit,
        bytes: u64,
        elapsed_ms: u64,
        done: u32,
    },
    Complete(Option<ba_farm::Device>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pixels {
    started_us: u64,
    ended_us: u64,
    attempt: Id,
    unit: Unit,
    bytes: u64,
    elapsed_ms: u64,
}

pub(super) fn read<T: DeserializeOwned>(s: &mut Stream) -> Result<T> {
    read_frame_with_limit(s, REQUEST_LIMIT)?.context("broker closed")
}
pub(super) fn write<T: Serialize>(s: &mut Stream, m: &T) -> Result<()> {
    Ok(write_frame_with_limit(s, m, REQUEST_LIMIT)?)
}
fn body(s: &mut Stream, n: u64, max: usize) -> Result<Vec<u8>> {
    ensure!((1..=max as u64).contains(&n), "invalid bulk length");
    let mut data = vec![0; n as usize];
    s.read_exact(&mut data)?;
    Ok(data)
}

fn check_owner(s: &Stream) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
        let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: the socket stays open and cred has exactly the reported capacity.
        let rc = unsafe {
            libc::getsockopt(
                s.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                cred.as_mut_ptr().cast(),
                &mut size,
            )
        };
        ensure!(
            rc == 0 && size as usize == std::mem::size_of::<libc::ucred>(),
            "missing peer identity"
        );
        // SAFETY: SO_PEERCRED returned a complete ucred.
        ensure!(
            unsafe { cred.assume_init() }.uid == ba_supervisor::paths::effective_uid(),
            "wrong peer"
        );
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: both output pointers are valid for the call.
        ensure!(
            unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) } == 0
                && uid == ba_supervisor::paths::effective_uid(),
            "wrong peer"
        );
    }
    s.set_read_timeout(Some(INITIAL))?;
    s.set_write_timeout(Some(INITIAL))?;
    Ok(())
}

pub(super) fn cap_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".cap");
    p.into()
}

pub(super) fn connect(path: &Path) -> Result<Stream> {
    let mut s = transport::connect(path)?;
    check_owner(&s)?;
    let cap = fs::read(cap_path(path))?;
    ensure!(cap.len() == 32, "invalid broker capability");
    s.write_all(&cap)?;
    Ok(s)
}

pub(super) struct Listener {
    path: PathBuf,
    cap: Hash,
    inner: transport::Listener,
}

impl Listener {
    /// Caller already holds the exclusive identity and runtime locks.
    pub fn bind(path: PathBuf, cap: Hash) -> Result<Self> {
        transport::remove_endpoint(&path)?;
        let inner = transport::bind(&path)?;
        durable::write_atomic(&cap_path(&path), &cap)?;
        Ok(Self { path, cap, inner })
    }

    pub fn accept(&self) -> Result<Stream> {
        let (mut s, _) = self.inner.accept()?;
        check_owner(&s)?;
        let mut given = [0; 32];
        s.read_exact(&mut given)?;
        ensure!(given == self.cap, "invalid broker capability");
        Ok(s)
    }

    pub fn sessions(self, root: PathBuf, home: Home) {
        let rt = Handle::current();
        let slots = Arc::new(Semaphore::new(16));
        thread::spawn(move || {
            loop {
                let Ok(s) = self.accept() else { continue };
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                let (root, home, rt) = (root.clone(), home.clone(), rt.clone());
                thread::spawn(move || {
                    let _slot = slot;
                    let _ = session(s, &root, &home, &rt);
                });
            }
        });
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = transport::remove_endpoint(&self.path);
        let _ = fs::remove_file(cap_path(&self.path));
    }
}

fn session(mut s: Stream, root: &Path, home: &Home, rt: &Handle) -> Result<()> {
    let (spec, generation, size) = match read::<Open>(&mut s)? {
        Open::LocalOnly { reason } => {
            home.local_only(&reason);
            return Ok(());
        }
        Open::Start {
            spec,
            generation,
            bytes,
        } => (spec, generation, bytes),
    };
    ensure!(
        farm::generation(root, &spec.session)? == Some(generation),
        "stale generation"
    );
    if !home.ready(generation, spec.recipe.device) {
        return write(&mut s, &Reply::Local);
    }
    write(&mut s, &Reply::Upload)?;
    let scene = body(&mut s, size, MAX_SCENE)?;
    let Some(mut run) = home.start(spec, generation, scene)? else {
        return write(&mut s, &Reply::Local);
    };
    s.set_read_timeout(Some(RENDER))?;
    s.set_write_timeout(Some(RENDER))?;
    let (send, rx) = mpsc::sync_channel(1);
    let mut reader = s.try_clone()?;
    let (id, owner) = (run.id(), home.clone());
    // A disappearing actor cancels the run even if the broker is blocked
    // waiting for a remote frame or the local Blender call has not returned.
    let pump = thread::spawn(move || {
        while let Ok(p) = read::<Pixels>(&mut reader) {
            let Ok(bytes) = body(&mut reader, p.bytes, MAX_IMAGE) else {
                break;
            };
            if send.try_send((p, bytes)).is_err() {
                break;
            }
        }
        owner.cancel(id);
    });
    let result = drive(&mut run, &mut s, &rx, rt);
    drop(run);
    let _ = s.shutdown(Shutdown::Both);
    let _ = pump.join();
    result
}

fn drive(
    run: &mut RunHandle,
    s: &mut Stream,
    rx: &mpsc::Receiver<(Pixels, Vec<u8>)>,
    rt: &Handle,
) -> Result<()> {
    loop {
        match rt.block_on(run.next())? {
            Event::Render { attempt, unit } => {
                write(s, &Reply::Render { attempt, unit })?;
                let start = Instant::now();
                loop {
                    match rx.recv_timeout(Duration::from_secs(3)) {
                        Ok((p, data)) => {
                            ensure!(p.attempt == attempt && p.unit == unit, "wrong local unit");
                            rt.block_on(run.rendered(attempt, unit, data, p.elapsed_ms))?;
                            run.local_interval(unit, p.started_us, p.ended_us);
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout)
                            if start.elapsed() < RENDER && run.renew(attempt) =>
                        {
                            continue;
                        }
                        _ => bail!("actor lost"),
                    }
                }
            }
            Event::Verified {
                unit,
                png,
                elapsed_ms,
                done,
            } => {
                write(
                    s,
                    &Reply::Verified {
                        unit,
                        bytes: png.len() as u64,
                        elapsed_ms,
                        done,
                    },
                )?;
                s.write_all(&png)?;
            }
            Event::Complete => return write(s, &Reply::Complete(run.mixed())),
        }
    }
}

pub(super) struct Client {
    pub root: PathBuf,
    pub session: String,
}

fn failed(_: impl std::fmt::Display) -> CommandError {
    if jobs::is_cancelled() {
        CommandError::new(ErrorCode::JobCancelled, "Render cancelled")
    } else {
        CommandError::new(
            ErrorCode::BlenderError,
            "Render broker lost the run before publication",
        )
        .with_hint("Check ba status and retry the render.")
    }
}

/// The broker owns its own lease and connection deadlines. Bound only the
/// blocking exchange by these events; a local Blender call stays timed.
fn broker_wait<T>(exchange: impl FnOnce() -> T) -> T {
    let Some(scope) = jobs::current_scope() else {
        return exchange();
    };
    scope.emit_stage(super::WAIT_STAGE);
    let result = exchange();
    scope.emit_stage(super::RESUME_STAGE);
    result
}

impl FarmClient for Client {
    fn available(&self, _: &str) -> bool {
        farm::generation(&self.root, &self.session)
            .ok()
            .flatten()
            .is_some()
            && farm::snapshot(&self.root, true).is_some_and(|v| {
                v["role"] == "home"
                    && v["stale"] == false
                    && v["workers"].as_array().is_some_and(|a| {
                        a.iter().any(|p| p["id"] != "home" && p["state"] == "idle")
                    })
            })
    }

    fn local_only(&self, _: &str, reason: &'static str) {
        if let Ok(mut s) = connect(&farm::session_path(&self.root)) {
            let _ = write(
                &mut s,
                &Open::LocalOnly {
                    reason: reason.into(),
                },
            );
        }
    }

    fn run(
        &self,
        spec: &RunSpec,
        scene: &[u8],
        lane: &mut dyn RenderLane,
    ) -> Result<Outcome, CommandError> {
        let Ok(Some(generation)) = farm::generation(&self.root, &self.session) else {
            return Ok(Outcome::Local("local_only"));
        };
        let Ok(mut socket) = connect(&farm::session_path(&self.root)) else {
            return Ok(Outcome::Local("local_only"));
        };
        let mut spec = spec.clone();
        spec.session.clone_from(&self.session);
        // A synchronous GPU replica has a private progress scope but no
        // public job ID. Background invocations carry the actor's real ID.
        if spec.job.as_deref() == Some("render") {
            spec.job = None;
        }
        let total = spec.frames.len() as i32;
        let open = Open::Start {
            spec,
            generation,
            bytes: scene.len() as u64,
        };
        write(&mut socket, &open).map_err(failed)?;
        if !matches!(
            broker_wait(|| read::<Reply>(&mut socket)).map_err(failed)?,
            Reply::Upload
        ) {
            return Ok(Outcome::Local("local_only"));
        }
        socket.set_read_timeout(Some(RENDER)).map_err(failed)?;
        socket.set_write_timeout(Some(RENDER)).map_err(failed)?;
        let interrupt = socket.try_clone().map_err(failed)?;
        let cancel = jobs::cancel_check();
        let (guard, signal) = mpsc::channel::<()>();
        let pump = thread::spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                signal.recv_timeout(Duration::from_millis(20))
            {
                if cancel() {
                    transport::interrupt(&interrupt, Shutdown::Both);
                    jobs::render_cancel_if_ready();
                    break;
                }
            }
        });
        let result = (|| {
            broker_wait(|| socket.write_all(scene)).map_err(failed)?;
            let mut delivered = 0;
            loop {
                if jobs::is_cancelled() {
                    return Err(failed("cancelled"));
                }
                match broker_wait(|| read(&mut socket)).map_err(failed)? {
                    Reply::Local if delivered == 0 => return Ok(Outcome::Local("local_only")),
                    Reply::Render { attempt, unit } => {
                        let start = Instant::now();
                        let started_us = super::timestamp_us();
                        let data = lane.render(unit)?;
                        let frame = Pixels {
                            started_us,
                            ended_us: super::timestamp_us(),
                            attempt,
                            unit,
                            bytes: data.len() as u64,
                            elapsed_ms: start.elapsed().as_millis() as u64,
                        };
                        write(&mut socket, &frame).map_err(failed)?;
                        broker_wait(|| socket.write_all(&data)).map_err(failed)?;
                    }
                    Reply::Verified {
                        unit,
                        bytes,
                        elapsed_ms,
                        done,
                    } if done == delivered + 1 && done <= total as u32 => {
                        let png =
                            broker_wait(|| body(&mut socket, bytes, MAX_IMAGE)).map_err(failed)?;
                        lane.verified(unit, &png, elapsed_ms)?;
                        delivered = done;
                    }
                    Reply::Complete(other) if delivered == total as u32 => {
                        return Ok(other.map_or(Outcome::Complete, Outcome::Mixed));
                    }
                    _ => return Err(failed("invalid local receipt")),
                }
            }
        })();
        drop(guard);
        let _ = pump.join();
        result
    }
}
