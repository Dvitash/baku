//! Bounded concurrent execution for the modern stdio era.
//!
//! [`super::serve`] reads frames and answers what needs no daemon; each modern request
//! runs on its own forked [`McpServer`] in one of three fixed worker lanes, and one
//! writer thread owns stdout so every frame (progress included) is written whole and
//! never interleaved.
//!
//! A fork moves to its worker, so [`McpServer`] (and the boxed `RpcClient` in it) must
//! be `Send`. Nothing here shares a server between threads: a worker drops its fork,
//! and with it that client, when the request ends.

use crate::client::Cancellation;
use crate::jsonrpc::{INTERNAL_ERROR, INVALID_REQUEST, ProtocolError, error_response};
use crate::server::{McpServer, ProgressSink};
use crate::tools::DESCRIBE_TOOL;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Frames longer than this are refused without buffering them (the same limit as
/// `server::MAX_MESSAGE_BYTES`).
pub(crate) const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Scene work: sessions run at most one call at a time, 8 sessions at once.
const WORK_SLOTS: usize = 8;
/// Control answers (ping, list, status, cancel, task/put): reserved so they never
/// queue behind a scene call.
const QUICK_SLOTS: usize = 4;
/// Blocking waits, each of which can sit for as long as its job runs.
const WAIT_SLOTS: usize = 32;
/// Admitted but not yet started requests; overload is explicit, not starvation.
const MAX_QUEUED: usize = 256;
/// One session cannot fill the work queue.
const MAX_QUEUED_PER_SESSION: usize = 64;
/// Frames handed to the writer before producers wait for it.
const WRITE_QUEUE: usize = 32;
/// How long EOF lets admitted work finish before it is cancelled.
pub(super) const EOF_GRACE: Duration = Duration::from_millis(500);
/// How long shutdown waits for the writer to flush what it was handed.
const WRITER_GRACE: Duration = Duration::from_secs(1);
/// Implementation-defined server error code for "retry when some work finished".
const SERVER_BUSY: i64 = -32000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Work,
    Quick,
    Wait,
}

impl Lane {
    fn index(self) -> usize {
        match self {
            Lane::Work => 0,
            Lane::Quick => 1,
            Lane::Wait => 2,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Lane::Work => "work",
            Lane::Quick => "quick",
            Lane::Wait => "wait",
        }
    }
}

/// Which lane a modern request takes, and (work only) the session whose FIFO it joins.
fn classify(message: &Value) -> (Lane, String) {
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if method != "tools/call" {
        return (Lane::Quick, String::new());
    }
    let params = message.get("params");
    let name = params
        .and_then(|params| params.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let name = name.replace('.', "_");
    let name = name.as_str();
    let arguments = params.and_then(|params| params.get("arguments"));
    let session = arguments
        .and_then(|arguments| arguments.get("session"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    const QUICK: &[&str] = &[
        "job_list",
        "job_status",
        "job_cancel",
        "session_shutdown",
        "session_list",
        "task",
        "put",
        "status",
        DESCRIBE_TOOL,
    ];
    if QUICK.contains(&name) {
        (Lane::Quick, String::new())
    } else if name == "job_wait" || name == "wait" {
        (Lane::Wait, String::new())
    } else if name == "session_ping"
        && arguments
            .and_then(|arguments| arguments.get("init_gpu"))
            .and_then(Value::as_bool)
            != Some(true)
    {
        (Lane::Quick, String::new())
    } else {
        (Lane::Work, session)
    }
}

/// One frame for the stdout writer.
enum Msg {
    Frame(Value),
    Close,
}

/// The response for a request this pool refuses.
fn busy(id: Value, reason: &str) -> Value {
    error_response(
        id,
        &ProtocolError::new(SERVER_BUSY, format!("server busy: {reason}"))
            .with_data(json!({"retryable": true})),
    )
}

/// An admitted request's cancellation, shared by the reader and its worker.
struct Flight {
    seq: u64,
    progress: Option<Value>,
    cancelled: Arc<AtomicBool>,
    cancel: Cancellation,
}

struct Job {
    bytes: usize,
    seq: u64,
    /// The request id as a map key (`None` for a request without one).
    key: Option<String>,
    lane: Lane,
    /// Session whose per-session FIFO the work joins (`""` for no session).
    session: String,
    message: Value,
    server: McpServer,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct Inner {
    /// Work, quick and wait queues in admission order.
    queues: [VecDeque<Job>; 3],
    /// Work sessions currently served: at most one job of a session at a time.
    running: HashMap<String, usize>,
    /// Request id key to its in-flight admission, for duplicate detection.
    inflight: HashMap<String, Flight>,
    queued: usize,
    sending: usize,
    bytes: usize,
    queued_by_session: HashMap<String, usize>,
    closed: bool,
    seq: u64,
}

#[derive(Default)]
struct Shared {
    inner: Mutex<Inner>,
    ready: Condvar,
}

/// The lane workers, the writer and the admission state of one stdio connection.
pub struct Pool {
    shared: Arc<Shared>,
    out: SyncSender<Msg>,
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl Pool {
    /// Spawn the writer and the fixed lane workers over `output`.
    pub fn start(output: impl Write + Send + 'static) -> Self {
        let (out, frames) = mpsc::sync_channel(WRITE_QUEUE);
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        spawn_writer(output, frames, done.clone());
        let shared = Arc::new(Shared::default());
        for (lane, slots) in [
            (Lane::Work, WORK_SLOTS),
            (Lane::Quick, QUICK_SLOTS),
            (Lane::Wait, WAIT_SLOTS),
        ] {
            for slot in 0..slots {
                let shared = shared.clone();
                let out = out.clone();
                thread::Builder::new()
                    .name(format!("mcp-{}-{slot}", lane.name()))
                    .spawn(move || worker(shared, lane, out))
                    .expect("spawn an MCP worker");
            }
        }
        Self { shared, out, done }
    }

    /// The reader's sink for a legacy call's `notifications/progress` frames.
    pub fn progress_sink(&self) -> ProgressSink {
        self.sink(None)
    }

    /// A sink for one admitted request; it stops once the request is cancelled, so no
    /// frame follows its terminal one.
    fn sink(&self, cancelled: Option<Arc<AtomicBool>>) -> ProgressSink {
        let out = self.out.clone();
        Box::new(move |notification| {
            let live = cancelled
                .as_ref()
                .is_none_or(|cancelled| !cancelled.load(Ordering::SeqCst));
            if live {
                let _ = out.send(Msg::Frame(notification));
            }
        })
    }

    /// Write one frame through the writer thread.
    pub fn write(&self, frame: Value) {
        let _ = self.out.send(Msg::Frame(frame));
    }

    /// Admit one validated modern request as a forked, request-local server.
    ///
    /// `Err` is the response frame when the id is already in flight or the bounded
    /// queues are full. Only the reader thread calls this, so admission order is
    /// frame order.
    pub fn admit(&self, server: &McpServer, message: Value, bytes: usize) -> Result<(), Value> {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let key = (!id.is_null()).then(|| serde_json::to_string(&id).unwrap_or_default());
        let (lane, session) = classify(&message);
        let cancel = Cancellation::default();
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut fork = server.fork(cancel.clone());
        fork.set_progress_sink(Some(self.sink(Some(cancelled.clone()))));
        let mut inner = self.shared.inner.lock().unwrap();
        if let Some(key) = &key
            && inner.inflight.contains_key(key)
        {
            return Err(error_response(
                id,
                &ProtocolError::new(
                    INVALID_REQUEST,
                    "duplicate request id: that id is still in flight",
                )
                .with_data(json!({"retryable": false})),
            ));
        }
        let progress = message.pointer("/params/_meta/progressToken").cloned();
        if progress.is_some() && inner.inflight.values().any(|f| f.progress == progress) {
            return Err(error_response(
                id,
                &ProtocolError::invalid_params("Duplicate progressToken in flight"),
            ));
        }
        // Keep space for a task/put or cancellation even under work-lane pressure.
        let reserve = if lane == Lane::Quick { 0 } else { QUICK_SLOTS };
        let budget = if lane == Lane::Quick {
            3 * MAX_FRAME_BYTES
        } else {
            2 * MAX_FRAME_BYTES
        };
        if inner.queued + reserve >= MAX_QUEUED || inner.bytes + bytes > budget {
            return Err(busy(
                id,
                "too many requests are pending; retry when some finish",
            ));
        }
        if lane == Lane::Work
            && inner
                .queued_by_session
                .get(&session)
                .is_some_and(|queued| *queued >= MAX_QUEUED_PER_SESSION)
        {
            return Err(busy(
                id,
                &format!("too many requests are pending for session '{session}'"),
            ));
        }
        inner.seq += 1;
        let seq = inner.seq;
        inner.queued += 1;
        inner.bytes += bytes;
        if lane == Lane::Work {
            *inner.queued_by_session.entry(session.clone()).or_default() += 1;
        }
        if let Some(key) = &key {
            inner.inflight.insert(
                key.clone(),
                Flight {
                    progress,
                    seq,
                    cancelled: cancelled.clone(),
                    cancel: cancel.clone(),
                },
            );
        }
        inner.queues[lane.index()].push_back(Job {
            bytes,
            seq,
            key,
            lane,
            session,
            message,
            server: fork,
            cancelled,
        });
        drop(inner);
        self.shared.ready.notify_all();
        Ok(())
    }

    /// Stop the in-flight or queued request `id` (a `notifications/cancelled`).
    ///
    /// A queued job is dropped before it starts; a running one has its worker socket
    /// closed and its late response dropped. The id is free again at once.
    pub fn cancel(&self, id: &Value) -> bool {
        let key = serde_json::to_string(id).unwrap_or_default();
        let (flight, queued) = {
            let mut inner = self.shared.inner.lock().unwrap();
            let Some(flight) = inner.inflight.remove(&key) else {
                return false;
            };
            let mut queued = None;
            for index in 0..inner.queues.len() {
                let position = inner.queues[index]
                    .iter()
                    .position(|job| job.seq == flight.seq);
                if let Some(position) = position {
                    let job = inner.queues[index].remove(position).unwrap();
                    unqueue(&mut inner, &job);
                    queued = Some(job);
                    break;
                }
            }
            (flight, queued)
        };
        // Dropped outside the lock: a queued fork's client is never connected.
        drop(queued);
        flight.cancelled.store(true, Ordering::SeqCst);
        flight.cancel.cancel();
        self.shared.ready.notify_all();
        true
    }

    /// Let work admitted before EOF finish, up to `timeout`, so a client that closed
    /// stdin after its last request still gets it; a blocked wait is cancelled after.
    pub fn drain(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut inner = self.shared.inner.lock().unwrap();
        while inner.queued > 0 || inner.sending > 0 || !inner.inflight.is_empty() {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let (guard, _) = self
                .shared
                .ready
                .wait_timeout(inner, deadline - now)
                .unwrap();
            inner = guard;
        }
    }

    /// Cancel everything still admitted, stop the lanes and flush the writer.
    pub(super) fn shutdown(&mut self) {
        if self.shared.inner.lock().unwrap().closed {
            return;
        }
        let (flights, jobs) = {
            let mut inner = self.shared.inner.lock().unwrap();
            inner.closed = true;
            let flights: Vec<Flight> = inner.inflight.drain().map(|(_, flight)| flight).collect();
            let mut jobs = Vec::new();
            for queue in &mut inner.queues {
                jobs.extend(queue.drain(..));
            }
            inner.queued = 0;
            inner.queued_by_session.clear();
            (flights, jobs)
        };
        for flight in flights {
            flight.cancelled.store(true, Ordering::SeqCst);
            flight.cancel.cancel();
        }
        // Outside the lock: dropping a fork closes its daemon client.
        drop(jobs);
        self.shared.ready.notify_all();
        // Never wait for a writer the client stopped reading from.
        let _ = self.out.try_send(Msg::Close);
        let (lock, ready) = &*self.done;
        let mut done = lock.lock().unwrap();
        let deadline = Instant::now() + WRITER_GRACE;
        while !*done {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) = ready.wait_timeout(done, deadline - now).unwrap();
            done = guard;
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Run jobs of one lane until the pool closes.
fn worker(shared: Arc<Shared>, lane: Lane, out: SyncSender<Msg>) {
    loop {
        let Some(mut job) = next_job(&shared, lane) else {
            return;
        };
        let id = job.message.get("id").cloned().unwrap_or(Value::Null);
        let message = std::mem::take(&mut job.message);
        // A failing request must not take its lane (and the session's FIFO) down with it.
        let response = catch_unwind(AssertUnwindSafe(|| job.server.handle_message(message)))
            .unwrap_or_else(|_| {
                Some(error_response(
                    id,
                    &ProtocolError::new(INTERNAL_ERROR, "the server failed to handle this request"),
                ))
            });
        // Retire the ID before the writer can make its response visible:
        // the peer may immediately reuse it. EOF still waits for the send.
        let live = complete(&shared, &job);
        if live
            && !job.cancelled.load(Ordering::SeqCst)
            && let Some(response) = response
        {
            let _ = out.send(Msg::Frame(response));
        }
        shared.inner.lock().unwrap().sending -= 1;
        shared.ready.notify_all();
    }
}

/// The next startable job of `lane`, waiting for one; `None` once the pool closes.
fn next_job(shared: &Shared, lane: Lane) -> Option<Job> {
    let mut inner = shared.inner.lock().unwrap();
    loop {
        if let Some(job) = startable(&mut inner, lane) {
            return Some(job);
        }
        if inner.closed {
            return None;
        }
        inner = shared.ready.wait(inner).unwrap();
    }
}

/// Oldest job of `lane` whose session is free, dropping cancelled ones on the way.
fn startable(inner: &mut Inner, lane: Lane) -> Option<Job> {
    let index = lane.index();
    let mut position = 0;
    while position < inner.queues[index].len() {
        if inner.queues[index][position]
            .cancelled
            .load(Ordering::SeqCst)
        {
            let job = inner.queues[index].remove(position).unwrap();
            unqueue(inner, &job);
            continue;
        }
        // A session's earlier call runs first: never start its next one beside it.
        let blocked = lane == Lane::Work
            && inner
                .running
                .contains_key(&inner.queues[index][position].session);
        if blocked {
            position += 1;
            continue;
        }
        let job = inner.queues[index].remove(position).unwrap();
        unqueue(inner, &job);
        if lane == Lane::Work {
            *inner.running.entry(job.session.clone()).or_default() += 1;
        }
        return Some(job);
    }
    None
}

/// Account for a job that left its queue without running.
fn unqueue(inner: &mut Inner, job: &Job) {
    inner.queued = inner.queued.saturating_sub(1);
    inner.bytes -= job.bytes;
    if job.lane == Lane::Work
        && let Some(queued) = inner.queued_by_session.get_mut(&job.session)
    {
        *queued = queued.saturating_sub(1);
        if *queued == 0 {
            inner.queued_by_session.remove(&job.session);
        }
    }
}

/// Release a job's id and session slot, waking the next request of that session.
fn complete(shared: &Shared, job: &Job) -> bool {
    let mut inner = shared.inner.lock().unwrap();
    let ours = job.key.as_ref().is_some_and(|key| {
        inner
            .inflight
            .get(key)
            .is_some_and(|flight| flight.seq == job.seq)
    });
    if ours && let Some(key) = &job.key {
        inner.inflight.remove(key);
    }
    if job.lane == Lane::Work
        && let Some(running) = inner.running.get_mut(&job.session)
    {
        *running -= 1;
        if *running == 0 {
            inner.running.remove(&job.session);
        }
    }
    inner.sending += 1;
    ours
}

/// Own stdout: one complete frame per write, in admission order, until Close or a
/// broken pipe (then drain, so no producer ever waits on a dead client).
fn spawn_writer(
    mut output: impl Write + Send + 'static,
    frames: Receiver<Msg>,
    done: Arc<(Mutex<bool>, Condvar)>,
) {
    thread::Builder::new()
        .name("mcp-stdout".to_string())
        .spawn(move || {
            while let Ok(message) = frames.recv() {
                match message {
                    Msg::Close => break,
                    Msg::Frame(frame) => {
                        if write_frame(&mut output, &frame).is_err() {
                            while let Ok(message) = frames.recv() {
                                if let Msg::Close = message {
                                    break;
                                }
                            }
                            break;
                        }
                    }
                }
            }
            *done.0.lock().unwrap() = true;
            done.1.notify_all();
        })
        .expect("spawn the MCP stdout writer");
}

fn write_frame(output: &mut impl Write, frame: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(frame).unwrap_or_else(|error| {
        serde_json::to_vec(&error_response(
            Value::Null,
            &ProtocolError::new(
                INTERNAL_ERROR,
                format!("cannot serialize response: {error}"),
            ),
        ))
        .unwrap_or_default()
    });
    bytes.push(b'\n');
    output.write_all(&bytes)?;
    output.flush()
}

/// One frame read from the input.
pub(crate) enum Frame {
    /// A complete frame of this many bytes at the start of the buffer.
    Data(usize),
    Overlong,
    Eof,
}

/// Read one newline-terminated frame, buffering at most [`MAX_FRAME_BYTES`] of it;
/// a longer frame is consumed to its newline and reported as [`Frame::Overlong`].
pub(crate) fn read_frame(input: &mut impl BufRead, buffer: &mut Vec<u8>) -> io::Result<Frame> {
    buffer.clear();
    let mut overlong = false;
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            return Ok(if overlong {
                Frame::Overlong
            } else if buffer.is_empty() {
                Frame::Eof
            } else {
                Frame::Data(buffer.len())
            });
        }
        match available.iter().position(|byte| *byte == b'\n') {
            Some(position) => {
                if !overlong {
                    if buffer.len() + position > MAX_FRAME_BYTES {
                        overlong = true;
                    } else {
                        buffer.extend_from_slice(&available[..position]);
                    }
                }
                input.consume(position + 1);
                return Ok(if overlong {
                    Frame::Overlong
                } else {
                    Frame::Data(buffer.len())
                });
            }
            None => {
                let length = available.len();
                if buffer.len() + length > MAX_FRAME_BYTES {
                    overlong = true;
                } else {
                    buffer.extend_from_slice(available);
                }
                input.consume(length);
            }
        }
    }
}
