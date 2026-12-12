//! Keyed creator delivery over real stdio. A call refused before dispatch frees its
//! request key for a same-key retry; one whose frame was written keeps it and a retry
//! reports OUTCOME_UNKNOWN. The daemon is a fake fixed socket answering only
//! session.ping: no Blender, supervisor or GPU. Cancellation is released only after
//! the transport has signalled it, and key freedom is a flock probe, never a sleep.
use ba_mcp::{McpServer, SessionClient, SessionClientOptions};
use ba_protocol::error::{ErrorBody, ErrorCode};
use ba_protocol::{Request, Response, read_frame, write_frame};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SESSION: &str = "keyed";
const KEY: &str = "one-key";
const WAIT: Duration = Duration::from_secs(5);

struct Root(PathBuf);
impl Root {
    fn new(tag: &str) -> Self {
        let dir = Path::new("/tmp").join(format!("ba-keyed-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

enum Step {
    Reply(Option<ErrorCode>),
    RejectWrites,
    LoseReply,
    Hold {
        started: Sender<()>,
        go: Receiver<()>,
    },
}
struct Fake {
    socket: PathBuf,
    sent: Arc<Mutex<Vec<String>>>,
    thread: Option<JoinHandle<()>>,
}
impl Fake {
    fn start(dir: &Path, steps: Vec<Step>) -> Self {
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = sent.clone();
        let thread = thread::spawn(move || {
            for step in steps {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let Ok(Some(ping)) = read_frame::<_, Request>(&mut stream) else {
                    continue;
                };
                if let Step::Hold { started, go } = &step {
                    started.send(()).unwrap();
                    go.recv_timeout(WAIT).unwrap();
                }
                // Let identity succeed but make the mutation's first write fail.
                if matches!(step, Step::RejectWrites) {
                    stream.shutdown(std::net::Shutdown::Read).unwrap();
                }
                let pong = json!({"pong": true, "session_id": SESSION});
                write_frame(&mut stream, &Response::ok(ping.id, pong, 0.0)).unwrap();
                match step {
                    Step::Reply(code) => {
                        let Some(request) = command(&mut stream, &log, WAIT) else {
                            continue;
                        };
                        let response = match code {
                            Some(code) => {
                                Response::err(request.id, ErrorBody::new(code, "refused"), 0.0)
                            }
                            None => Response::ok(request.id, json!({"reset": true}), 0.0),
                        };
                        write_frame(&mut stream, &response).unwrap();
                    }
                    Step::LoseReply => {
                        let _ = command(&mut stream, &log, WAIT);
                    }
                    // A cancelled caller must not send its command.
                    Step::Hold { .. } => {
                        let _ = command(&mut stream, &log, Duration::from_millis(700));
                    }
                    Step::RejectWrites => {}
                }
            }
        });
        Self {
            socket,
            sent,
            thread: Some(thread),
        }
    }
    fn commands(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
    fn finish(&mut self) {
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}
fn command(stream: &mut UnixStream, log: &Mutex<Vec<String>>, wait: Duration) -> Option<Request> {
    stream.set_read_timeout(Some(wait)).ok()?;
    let request = read_frame::<_, Request>(stream).ok()??;
    log.lock().unwrap().push(request.cmd.clone());
    Some(request)
}

struct Mcp {
    stdin: Option<UnixStream>,
    stdout: BufReader<UnixStream>,
    server: Option<JoinHandle<std::io::Result<usize>>>,
}
impl Mcp {
    fn start(root: &Path, socket: &Path) -> Self {
        let options = SessionClientOptions {
            session_id: SESSION.into(),
            runtime_dir: Some(root.into()),
            socket_path: Some(socket.into()),
            token: None,
            autostart: false,
            respect_env: false,
            daemon_bin: None,
            cli_bin: None,
        };
        let mut server = McpServer::new(Box::new(SessionClient::new(options.clone())));
        server.enable_routing(options);
        let (stdin, feed) = UnixStream::pair().unwrap();
        let (stdout, sink) = UnixStream::pair().unwrap();
        stdout
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let handle =
            thread::spawn(move || ba_mcp::stdio::serve(&mut server, BufReader::new(feed), sink));
        Self {
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            server: Some(handle),
        }
    }
    fn send(&mut self, frame: Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        writeln!(stdin, "{frame}").unwrap();
    }
    fn reply(&mut self, id: i64) -> Value {
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "stdio closed before {id}"
            );
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == json!(id) {
                return frame;
            }
        }
    }
    fn call(&mut self, id: i64, key: &str) -> Value {
        self.send(call_frame(id, key));
        self.reply(id)
    }
    /// EOF; the server returns only after shutdown cancelled admitted work.
    fn close(&mut self) {
        self.stdin = None;
        self.server.take().unwrap().join().unwrap().unwrap();
    }
}

fn meta() -> Value {
    json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {}})
}
fn call_frame(id: i64, key: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
        "name": "session_reset", "arguments": {"session": SESSION, "request_key": key}, "_meta": meta()}})
}
fn code(reply: &Value) -> &str {
    reply["result"]["structuredContent"]["code"]
        .as_str()
        .unwrap_or_default()
}
fn receipt_count(root: &Path) -> usize {
    let dir = std::fs::read_dir(root.join("receipts"))
        .ok()
        .into_iter()
        .flatten()
        .flatten();
    dir.filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .count()
}
/// Whether the key lock is free: the pending operation's outcome is settled.
fn key_free(root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root.join("receipts")) else {
        return false;
    };
    let key = |entry: &std::fs::DirEntry| entry.file_name().to_string_lossy().starts_with("key-");
    let Some(entry) = entries.filter_map(Result::ok).find(key) else {
        return false;
    };
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(entry.path())
    else {
        return false;
    };
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

#[test]
fn a_pre_send_failure_and_a_definite_refusal_free_the_key() {
    let root = Root::new("pre-send");
    let refused = Step::Reply(Some(ErrorCode::SessionStopping));
    let steps = vec![
        Step::RejectWrites,
        refused,
        Step::Reply(None),
        Step::Reply(None),
    ];
    let mut fake = Fake::start(&root.0, steps);
    let mut mcp = Mcp::start(&root.0, &fake.socket);
    let failed = mcp.call(1, "before");
    assert_eq!(code(&failed), "CONNECTION_ERROR", "{failed}");
    assert_eq!(receipt_count(&root.0), 0, "a failed write kept a fence");
    let stopped = mcp.call(2, KEY);
    assert_eq!(code(&stopped), "SESSION_STOPPING", "{stopped}");
    assert_eq!(receipt_count(&root.0), 0, "a refusal kept a fence");
    for (id, key) in [(3, "before"), (4, KEY)] {
        let retried = mcp.call(id, key);
        assert!(retried["result"]["isError"] != true, "{retried}");
    }
    let replay = mcp.call(5, KEY);
    assert!(replay["result"]["isError"] != true, "{replay}");
    assert_eq!(
        fake.commands(),
        3,
        "expected one refusal, two successful retries and no replay send"
    );
    mcp.close();
    fake.finish();
}

#[test]
fn a_reply_lost_after_the_send_keeps_the_key_unknown() {
    let root = Root::new("post-send");
    let mut fake = Fake::start(&root.0, vec![Step::LoseReply]);
    let mut mcp = Mcp::start(&root.0, &fake.socket);
    let lost = mcp.call(1, KEY);
    assert_eq!(code(&lost), "OUTCOME_UNKNOWN", "{lost}");
    assert_eq!(receipt_count(&root.0), 1, "a written call kept no receipt");
    let retried = mcp.call(2, KEY);
    assert_eq!(code(&retried), "OUTCOME_UNKNOWN", "{retried}");
    assert_eq!(fake.commands(), 1, "the retry sent the mutation again");
    assert_eq!(receipt_count(&root.0), 1);
    mcp.close();
    fake.finish();
}

fn assert_cancelled_discards(tag: &str, eof: bool) {
    let root = Root::new(tag);
    let (started, started_rx) = channel();
    let (go, go_rx) = channel();
    let mut fake = Fake::start(&root.0, vec![Step::Hold { started, go: go_rx }]);
    let mut mcp = Mcp::start(&root.0, &fake.socket);
    mcp.send(call_frame(1, KEY));
    started_rx.recv_timeout(WAIT).unwrap();
    if eof {
        mcp.close();
    } else {
        let cancel = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}});
        mcp.send(cancel);
        // This answer proves the reader handled the cancellation before it.
        let list =
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {"_meta": meta()}});
        mcp.send(list);
        mcp.reply(2);
    }
    assert_eq!(receipt_count(&root.0), 0, "the fence preceded identity");
    go.send(()).unwrap();
    let deadline = Instant::now() + WAIT;
    while !key_free(&root.0) {
        assert!(Instant::now() < deadline, "the operation did not settle");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(receipt_count(&root.0), 0, "a cancelled call kept its fence");
    if !eof {
        mcp.close();
    }
    fake.finish();
    assert_eq!(fake.commands(), 0, "a cancelled call sent its command");
}

#[test]
fn a_cancel_notification_before_the_send_discards_the_fence() {
    assert_cancelled_discards("cancel", false);
}

#[test]
fn stdin_eof_before_the_send_discards_the_fence() {
    assert_cancelled_discards("eof", true);
}
