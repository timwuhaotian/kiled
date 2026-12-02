//! A running language server: its process, the threads that carry its messages, and the
//! requests waiting for answers (DESIGN.md §6.3).
//!
//! The server runs in a process group of its own, so whatever it starts (tsserver, a
//! proc-macro server) ends with it. One thread owns the child: when asked to stop, or when the
//! server closes its output, it gives the server [`GRACE`] to exit, kills its group, and only
//! then reaps it. A pid isn't reused until it is reaped, so the group signalled is always ours.

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, VecDeque},
    ffi::OsStr,
    io::{self, BufRead, BufReader},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    pin::Pin,
    process::{Child, ChildStderr, Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, TryLockError,
        atomic::{AtomicBool, AtomicI64, Ordering},
        mpsc,
    },
    task::{Context, Poll},
    thread,
    time::{Duration, Instant},
};

use futures::{
    FutureExt as _,
    channel::{mpsc as async_mpsc, oneshot},
};
use ropey::Rope;
use serde_json::{Value, json};

use super::{
    protocol,
    transport::{read_message, write_message},
};
use crate::sys;

/// How long a server has to exit on its own once told to (or once its output closed).
const GRACE: Duration = Duration::from_secs(1);
/// How long `shutdown` may go unanswered before `exit` is sent anyway.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(1);
/// Lines of the server's stderr kept to explain an early exit.
const STDERR_TAIL: usize = 12;
/// How long a whole-text `didChange` is held back for a later one to replace: a server
/// synced in full is sent the whole document per change, which per keystroke is megabytes.
const SETTLE: Duration = Duration::from_millis(50);
/// The longest one is held back while changes keep coming, so typing without a pause still
/// reaches the server.
const SETTLE_MAX: Duration = Duration::from_millis(250);

/// How long whole-text changes are held back: [`SETTLE`] and [`SETTLE_MAX`], but for tests
/// that must not depend on how fast a loaded machine gets from one send to the next.
#[derive(Clone, Copy, Debug)]
struct Settle {
    /// Held this long after the latest change.
    quiet: Duration,
    /// But never longer than this after the first one held.
    max: Duration,
}

impl Default for Settle {
    fn default() -> Self {
        Self {
            quiet: SETTLE,
            max: SETTLE_MAX,
        }
    }
}
/// What a request that can't be answered any more fails with.
pub const STOPPED: &str = "the language server stopped; check the status bar for details";
/// LSP's code for a request the server dropped because the document changed under it.
pub const CONTENT_MODIFIED: i64 = -32801;
/// LSP's code for a request the server dropped because it was cancelled.
pub const REQUEST_CANCELLED: i64 = -32800;

/// Why a request failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestError {
    /// The server's error code; `None` when the failure is Kiled's side of it: the server
    /// stopped, or didn't answer in time.
    pub code: Option<i64>,
    /// What went wrong, for the user.
    pub message: String,
}

impl RequestError {
    fn local(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }

    /// The server gave up on it because it no longer applies (the document changed, or it
    /// was cancelled): nothing the user needs to hear about.
    #[must_use]
    pub fn is_stale(&self) -> bool {
        matches!(self.code, Some(CONTENT_MODIFIED | REQUEST_CANCELLED))
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RequestError {}

/// What a server sends besides answers.
#[derive(Debug)]
pub enum Event {
    /// A notification: diagnostics, progress, a message for the user.
    Notification {
        /// Its method.
        method: String,
        /// Its params.
        params: Value,
    },
    /// The server is gone and reaped. `status` is its exit code if it exited by itself;
    /// `stderr` holds its last lines; `broken` says what was wrong with its output, if that
    /// is why it was stopped.
    Exited {
        /// Exit code.
        status: Option<i32>,
        /// The end of what it wrote to stderr.
        stderr: String,
        /// A message Kiled couldn't read (a malformed header): the server was stopped for it.
        broken: Option<String>,
    },
}

type Reply = Box<dyn FnOnce(Result<Value, RequestError>) + Send>;

/// What the writer thread is handed. Everything is turned into JSON there, not on the
/// caller's (the UI's) thread.
enum Outgoing {
    /// Written in turn.
    Message(Value),
    /// A whole-text `didChange`: held back [`SETTLE`] and replaced by a later one for the
    /// same document, but written before anything sent after it.
    Whole(Whole),
}

struct Whole {
    uri: String,
    version: i64,
    text: Rope,
}

impl Whole {
    fn message(&self) -> Value {
        message(
            None,
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": self.uri, "version": self.version},
                "contentChanges": [{"text": self.text.to_string()}],
            }),
        )
    }
}

struct Shared {
    /// Requests waiting for answers; `None` once the server's output closed, when no more
    /// will come.
    pending: Mutex<Option<HashMap<i64, Reply>>>,
    /// Why reading the server's output failed, if it did.
    broken: Mutex<Option<String>>,
    /// Set, under the lock, once the server is reaped: from then on its pid isn't ours.
    reaped: Mutex<bool>,
    pid: u32,
    root: PathBuf,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A language server we started.
pub struct Client {
    outgoing: mpsc::Sender<Outgoing>,
    shared: Arc<Shared>,
    /// Requests with a deadline, for the thread that fails them when it passes.
    deadlines: mpsc::Sender<(Instant, i64)>,
    next_id: AtomicI64,
    stop: mpsc::Sender<()>,
    stopping: AtomicBool,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("pid", &self.shared.pid)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Starts `program` in `root` with `path` as its `PATH`. Returns the client and the
    /// stream of what the server sends besides answers; the stream ends after
    /// [`Event::Exited`].
    ///
    /// # Errors
    /// If the program can't be started.
    pub fn start(
        program: &Path,
        args: &[&str],
        root: &Path,
        path: &OsStr,
    ) -> io::Result<(Self, async_mpsc::UnboundedReceiver<Event>)> {
        Self::start_settling(program, args, root, path, Settle::default())
    }

    fn start_settling(
        program: &Path,
        args: &[&str],
        root: &Path,
        path: &OsStr,
        settle: Settle,
    ) -> io::Result<(Self, async_mpsc::UnboundedReceiver<Event>)> {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(root)
            .env("PATH", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let missing = || io::Error::other("no pipe to the server");
        let stdin = child.stdin.take().ok_or_else(missing)?;
        let stdout = child.stdout.take().ok_or_else(missing)?;
        let stderr = child.stderr.take().ok_or_else(missing)?;
        let shared = Arc::new(Shared {
            pending: Mutex::new(Some(HashMap::new())),
            broken: Mutex::new(None),
            reaped: Mutex::new(false),
            pid: child.id(),
            root: root.to_owned(),
        });
        let (events, events_rx) = async_mpsc::unbounded();
        let (outgoing, outgoing_rx) = mpsc::channel::<Outgoing>();
        let (stop, stop_rx) = mpsc::channel::<()>();
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let name = program.file_name().map_or_else(
            || "server".into(),
            |name| name.to_string_lossy().into_owned(),
        );

        thread::Builder::new()
            .name(format!("lsp-write {name}"))
            .spawn(move || write_out(stdin, &outgoing_rx, settle))?;

        keep_stderr(&name, stderr, Arc::clone(&tail))?;

        let reader_shared = Arc::clone(&shared);
        let reader_out = outgoing.clone();
        let reader_events = events.clone();
        let reader_stop = stop.clone();
        let reader_name = name.clone();
        thread::Builder::new()
            .name(format!("lsp-read {name}"))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    match read_message(&mut reader) {
                        Ok(Some(body)) => {
                            dispatch(&body, &reader_shared, &reader_out, &reader_events);
                        }
                        Ok(None) => break,
                        Err(err) => {
                            log::warn!("{reader_name}: unreadable output: {err}");
                            *lock(&reader_shared.broken) = Some(err.to_string());
                            break;
                        }
                    }
                }
                // Whatever is still waiting will never be answered.
                let waiting: Vec<Reply> = lock(&reader_shared.pending)
                    .take()
                    .into_iter()
                    .flat_map(HashMap::into_values)
                    .collect();
                for reply in waiting {
                    reply(Err(RequestError::local(STOPPED)));
                }
                let _ = reader_stop.send(());
            })?;

        own(&name, child, Arc::clone(&shared), stop_rx, tail, events)?;
        let deadlines = expire(&name, Arc::clone(&shared), outgoing.clone())?;

        Ok((
            Self {
                outgoing,
                shared,
                deadlines,
                next_id: AtomicI64::new(1),
                stop,
                stopping: AtomicBool::new(false),
            },
            events_rx,
        ))
    }

    /// The server's process id, which is also its process group's.
    pub fn pid(&self) -> u32 {
        self.shared.pid
    }

    /// The server's output has closed: nothing more will be answered.
    pub fn is_closed(&self) -> bool {
        lock(&self.shared.pending).is_none()
    }

    fn send(&self, message: Value) {
        let _ = self.outgoing.send(Outgoing::Message(message));
    }

    /// Sends a notification.
    pub fn notify(&self, method: &str, params: Value) {
        self.send(message(None, method, params));
    }

    /// Tells a server synced in full that `uri` is now `text`, as `version`. Held back
    /// briefly, so a burst of keystrokes sends the text once; a later change to the same
    /// document replaces it. Whatever is sent after it (a request, `didSave`, `didClose`)
    /// sends it first, so the server never answers about text it hasn't been given.
    pub fn change_whole(&self, uri: &str, version: i64, text: Rope) {
        let _ = self.outgoing.send(Outgoing::Whole(Whole {
            uri: uri.to_owned(),
            version,
            text,
        }));
    }

    /// Sends a request and returns its id, or `None` (with `reply` already told) when the
    /// server has stopped.
    fn call(&self, method: &str, params: Value, reply: Reply) -> Option<i64> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Some(pending) = lock(&self.shared.pending).as_mut() {
            pending.insert(id, reply);
        } else {
            reply(Err(RequestError::local(STOPPED)));
            return None;
        }
        self.send(message(Some(id), method, params));
        Some(id)
    }

    /// Sends a request; the future resolves to its result.
    ///
    /// # Errors
    /// The future fails with the server's error message, or if the server stops first.
    pub fn request(
        &self,
        method: &str,
        params: Value,
    ) -> impl Future<Output = Result<Value, String>> + Send + 'static + use<> {
        let (tx, rx) = oneshot::channel();
        self.call(
            method,
            params,
            Box::new(move |result| {
                let _ = tx.send(result);
            }),
        );
        async move {
            rx.await
                .unwrap_or_else(|_| Err(RequestError::local(STOPPED)))
                .map_err(|err| err.message)
        }
    }

    /// Sends a request that is given up on after `timeout` (never, if that is too long for a
    /// clock to reach, as [`Duration::MAX`] is), or as soon as the future is
    /// dropped: either way the server is told (`$/cancelRequest`) so it can stop working on
    /// it, and it no longer waits for an answer here.
    ///
    /// # Errors
    /// The future fails with the server's error (its code and message), if the server stops
    /// first, or if `timeout` passes.
    pub fn request_with(&self, method: &str, params: Value, timeout: Duration) -> Request {
        let (tx, rx) = oneshot::channel();
        let id = self.call(
            method,
            params,
            Box::new(move |result| {
                let _ = tx.send(result);
            }),
        );
        // A timeout too long to reach (`Duration::MAX`) is none: the request waits until it
        // is answered, dropped, or the server stops.
        if let Some(id) = id
            && let Some(deadline) = Instant::now().checked_add(timeout)
        {
            let _ = self.deadlines.send((deadline, id));
        }
        Request {
            id,
            answer: rx,
            done: false,
            shared: Arc::clone(&self.shared),
            outgoing: self.outgoing.clone(),
        }
    }

    /// Ends the server politely: `shutdown`, then `exit`, then (after [`GRACE`]) its group is
    /// killed and it is reaped. Returns at once.
    pub fn shutdown(&self) {
        if self.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        let (answered, wait) = mpsc::channel();
        self.call(
            "shutdown",
            Value::Null,
            Box::new(move |_| {
                let _ = answered.send(());
            }),
        );
        let outgoing = self.outgoing.clone();
        let stop = self.stop.clone();
        let spawned = thread::Builder::new()
            .name("lsp-shutdown".into())
            .spawn(move || {
                let _ = wait.recv_timeout(SHUTDOWN_WAIT);
                let _ = outgoing.send(Outgoing::Message(
                    json!({"jsonrpc": "2.0", "method": "exit"}),
                ));
                let _ = stop.send(());
            });
        if spawned.is_err() {
            let _ = self.stop.send(());
        }
    }

    /// For quitting, when nothing can wait: the server and everything it started get
    /// SIGTERM now.
    pub fn terminate(&self) {
        // Held only while the server is being killed and reaped, which a server that won't
        // die can make last: then it is ending already, and quitting doesn't wait for it.
        let reaped = match self.shared.reaped.try_lock() {
            Ok(reaped) => reaped,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        if !*reaped {
            let _ = sys::kill_group(self.shared.pid, libc::SIGTERM);
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A request sent with [`Client::request_with`]: resolves to its answer, and cancels it when
/// dropped first.
#[must_use = "a request is cancelled when dropped"]
pub struct Request {
    /// `None` when it was never sent (the server had stopped).
    id: Option<i64>,
    answer: oneshot::Receiver<Result<Value, RequestError>>,
    done: bool,
    shared: Arc<Shared>,
    outgoing: mpsc::Sender<Outgoing>,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Future for Request {
    type Output = Result<Value, RequestError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = std::task::ready!(self.answer.poll_unpin(cx));
        self.done = true;
        Poll::Ready(result.unwrap_or_else(|_| Err(RequestError::local(STOPPED))))
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if let Some(id) = self.id {
            cancel(id, &self.shared, &self.outgoing);
        }
    }
}

/// Stops waiting for request `id`, and tells the server if it hadn't answered yet.
fn cancel(id: i64, shared: &Shared, outgoing: &mpsc::Sender<Outgoing>) -> Option<Reply> {
    let reply = lock(&shared.pending).as_mut()?.remove(&id)?;
    let _ = outgoing.send(Outgoing::Message(message(
        None,
        "$/cancelRequest",
        json!({"id": id}),
    )));
    Some(reply)
}

/// The thread that fails requests whose deadline passed, and cancels them with the server.
/// It ends with the client.
fn expire(
    name: &str,
    shared: Arc<Shared>,
    outgoing: mpsc::Sender<Outgoing>,
) -> io::Result<mpsc::Sender<(Instant, i64)>> {
    let (deadlines, incoming) = mpsc::channel::<(Instant, i64)>();
    thread::Builder::new()
        .name(format!("lsp-timeout {name}"))
        .spawn(move || {
            let mut waiting: BinaryHeap<Reverse<(Instant, i64)>> = BinaryHeap::new();
            loop {
                let next = waiting.peek().map(|Reverse((at, _))| *at);
                let received = match next {
                    Some(at) => incoming.recv_timeout(at.saturating_duration_since(Instant::now())),
                    None => incoming
                        .recv()
                        .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                };
                match received {
                    Ok(deadline) => waiting.push(Reverse(deadline)),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
                let now = Instant::now();
                while let Some(Reverse((at, id))) = waiting.peek().copied()
                    && at <= now
                {
                    waiting.pop();
                    // Already answered, or given up on, if it isn't waiting any more.
                    if let Some(reply) = cancel(id, &shared, &outgoing) {
                        reply(Err(RequestError::local(
                            "the language server didn't answer in time",
                        )));
                    }
                }
            }
        })?;
    Ok(deadlines)
}

/// Writes the held changes, in the order they were first held.
fn flush(held: &mut Vec<Whole>, stdin: &mut impl io::Write) -> io::Result<()> {
    for change in held.drain(..) {
        write_message(stdin, &change.message().to_string())?;
    }
    Ok(())
}

/// The writer thread's work: writes what it is handed, in order, holding whole-text changes
/// back (see [`Client::change_whole`]). Ends when the server stops reading, or once the
/// client and everything holding a sender are gone, after writing what it still held.
fn write_out(mut stdin: impl io::Write, outgoing: &mpsc::Receiver<Outgoing>, settle: Settle) {
    // Held changes, one per document, in the order they were first held, and when the
    // oldest of them must go.
    let mut held: Vec<Whole> = Vec::new();
    let mut due: Option<Instant> = None;
    let mut held_since = Instant::now();
    loop {
        let next = match due {
            Some(at) => outgoing.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => outgoing
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        let written = match next {
            Ok(Outgoing::Whole(change)) => {
                let now = Instant::now();
                if held.is_empty() {
                    held_since = now;
                }
                // The newer text is all the server needs: the older one is never sent.
                match held.iter_mut().find(|old| old.uri == change.uri) {
                    Some(old) => *old = change,
                    None => held.push(change),
                }
                due = Some((now + settle.quiet).min(held_since + settle.max));
                Ok(())
            }
            // Anything else may be about the held text (a completion at the place just
            // typed, a save): that goes first.
            Ok(Outgoing::Message(message)) => {
                due = None;
                flush(&mut held, &mut stdin)
                    .and_then(|()| write_message(&mut stdin, &message.to_string()))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                due = None;
                flush(&mut held, &mut stdin)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = flush(&mut held, &mut stdin);
                return;
            }
        };
        if written.is_err() {
            return;
        }
    }
}

/// Logs what the server writes to stderr, and keeps its last lines to explain an exit.
fn keep_stderr(
    name: &str,
    stderr: ChildStderr,
    tail: Arc<Mutex<VecDeque<String>>>,
) -> io::Result<()> {
    let label = name.to_owned();
    thread::Builder::new()
        .name(format!("lsp-stderr {name}"))
        .spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                log::debug!("{label}: {line}");
                let mut tail = lock(&tail);
                if tail.len() == STDERR_TAIL {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        })
        .map(drop)
}

/// The thread that owns the child: once asked to stop (or the output closed, or the client
/// is gone) it gives the server [`GRACE`] to exit, kills its group, and reaps it.
fn own(
    name: &str,
    mut child: Child,
    shared: Arc<Shared>,
    stop: mpsc::Receiver<()>,
    tail: Arc<Mutex<VecDeque<String>>>,
    events: async_mpsc::UnboundedSender<Event>,
) -> io::Result<()> {
    thread::Builder::new()
        .name(format!("lsp-process {name}"))
        .spawn(move || {
            let _ = stop.recv();
            let deadline = Instant::now() + GRACE;
            while !sys::exited(shared.pid) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            let status = {
                let mut reaped = lock(&shared.reaped);
                // The leader isn't reaped yet, so this group is still the server's, and its
                // pid too: killed on its own as well, in case it left the group.
                let _ = sys::kill_group(shared.pid, libc::SIGKILL);
                let _ = child.kill();
                let status = child.wait().ok().and_then(|status| status.code());
                *reaped = true;
                status
            };
            let stderr = lock(&tail).iter().cloned().collect::<Vec<_>>().join("\n");
            let broken = lock(&shared.broken).clone();
            let _ = events.unbounded_send(Event::Exited {
                status,
                stderr,
                broken,
            });
        })
        .map(drop)
}

/// A request (with `id`) or a notification.
fn message(id: Option<i64>, method: &str, params: Value) -> Value {
    let mut message = serde_json::Map::new();
    message.insert("jsonrpc".into(), "2.0".into());
    if let Some(id) = id {
        message.insert("id".into(), id.into());
    }
    message.insert("method".into(), method.into());
    message.insert("params".into(), params);
    Value::Object(message)
}

/// Routes one message: answers to their requests, notifications to the events, and the
/// server's own requests answered here.
fn dispatch(
    body: &[u8],
    shared: &Shared,
    outgoing: &mpsc::Sender<Outgoing>,
    events: &async_mpsc::UnboundedSender<Event>,
) {
    let message: Value = match serde_json::from_slice(body) {
        Ok(message) => message,
        Err(err) => {
            log::warn!("unreadable message from a language server: {err}");
            return;
        }
    };
    let method = message.get("method").and_then(Value::as_str);
    match (method, message.get("id")) {
        (Some(method), Some(id)) => {
            // Answered here, and passed on: the app asks for its documents' problems again.
            if method == "workspace/diagnostic/refresh" {
                let _ = events.unbounded_send(Event::Notification {
                    method: method.to_owned(),
                    params: Value::Null,
                });
            }
            let response = match answer(method, message.get("params"), &shared.root) {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err(err) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": err},
                }),
            };
            let _ = outgoing.send(Outgoing::Message(response));
        }
        (Some(method), None) => {
            let _ = events.unbounded_send(Event::Notification {
                method: method.to_owned(),
                params: message.get("params").cloned().unwrap_or(Value::Null),
            });
        }
        (None, Some(id)) => {
            let reply = id
                .as_i64()
                .and_then(|id| lock(&shared.pending).as_mut()?.remove(&id));
            if let Some(reply) = reply {
                let result = match message.get("error") {
                    Some(error) => Err(RequestError {
                        code: error.get("code").and_then(Value::as_i64),
                        message: error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("the language server returned an error without a message")
                            .to_owned(),
                    }),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                reply(result);
            }
        }
        (None, None) => {}
    }
}

/// What Kiled answers the server's own requests with: no settings of its own, one
/// workspace folder, and yes to whatever it wants to register or report.
fn answer(method: &str, params: Option<&Value>, root: &Path) -> Result<Value, String> {
    match method {
        "workspace/configuration" => {
            let items = params
                .and_then(|params| params.get("items"))
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Ok(Value::Array(vec![Value::Null; items]))
        }
        "workspace/workspaceFolders" => Ok(protocol::workspace_folders(root)),
        // Said yes to so the server carries on, but nothing registered this way is used:
        // logged, for whoever wonders why a feature it offers this way doesn't work.
        "client/registerCapability" => {
            for method in params.map(protocol::registered_methods).unwrap_or_default() {
                log::info!("a language server registered {method}, which Kiled doesn't use");
            }
            Ok(Value::Null)
        }
        "client/unregisterCapability"
        | "window/workDoneProgress/create"
        | "window/showMessageRequest"
        | "workspace/diagnostic/refresh" => Ok(Value::Null),
        _ => Err(format!("{method} isn't supported")),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use futures::{StreamExt, executor::block_on};

    use super::*;

    /// A shell script speaking just enough LSP: it answers `initialize`, publishes one
    /// notification, starts a child that would outlive it, and exits on `exit`.
    const FAKE_SERVER: &str = r#"
sleep 300 &
echo $! > "$1"
reply() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r line; do
  case "$line" in
    Content-Length:*) len=${line#Content-Length: }; len=${len%$'\r'} ;;
    $'\r') body=$(dd bs=1 count="$len" 2>/dev/null)
      printf '%s\n' "$body" >> "$1.log"
      case "$body" in
        *'"initialize"'*) reply '{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}'
                          reply '{"jsonrpc":"2.0","method":"hello","params":{}}' ;;
        *'"shutdown"'*) reply '{"jsonrpc":"2.0","id":2,"result":null}' ;;
        *'"$/cancelRequest"'*) echo "$body" >> "$1.cancelled" ;;
        *'"textDocument/formatting"'*) id=${body#*'"id":'}; id=${id%%[,\}]*}
          reply '{"jsonrpc":"2.0","id":'"$id"',"error":{"code":-32801,"message":"modified"}}' ;;
        *'"exit"'*) exit 0 ;;
      esac ;;
  esac
done
"#;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kiled-lsp-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn alive(pid: i32) -> bool {
        Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn start_fake(dir: &Path) -> (Client, async_mpsc::UnboundedReceiver<Event>, PathBuf) {
        start_fake_settling(dir, Settle::default())
    }

    fn start_fake_settling(
        dir: &Path,
        settle: Settle,
    ) -> (Client, async_mpsc::UnboundedReceiver<Event>, PathBuf) {
        let script = dir.join("server.sh");
        std::fs::write(&script, FAKE_SERVER).unwrap();
        let grandchild = dir.join("grandchild.pid");
        let (client, events) = Client::start_settling(
            Path::new("/bin/bash"),
            &[script.to_str().unwrap(), grandchild.to_str().unwrap()],
            dir,
            &OsString::from("/bin:/usr/bin"),
            settle,
        )
        .unwrap();
        (client, events, grandchild)
    }

    #[test]
    fn requests_should_be_answered_and_notifications_delivered() {
        let dir = scratch("roundtrip");
        let (client, mut events, _) = start_fake(&dir);
        let result = block_on(client.request("initialize", json!({})));
        let event = block_on(events.next());
        client.shutdown();
        assert_eq!(result, Ok(json!({"capabilities": {}})));
        assert!(matches!(event, Some(Event::Notification { method, .. }) if method == "hello"));
    }

    #[test]
    fn shutdown_should_reap_the_server_and_end_what_it_started() {
        let dir = scratch("shutdown");
        let (client, mut events, grandchild) = start_fake(&dir);
        let _ = block_on(client.request("initialize", json!({})));
        let leftover: i32 = std::fs::read_to_string(&grandchild)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        client.shutdown();
        let exited = block_on(async {
            while let Some(event) = events.next().await {
                if let Event::Exited { status, .. } = event {
                    return Some(status);
                }
            }
            None
        });
        // The server exited by itself on `exit`; its background child was killed with
        // the group.
        assert_eq!((exited, alive(leftover)), (Some(Some(0)), false));
    }

    #[test]
    fn a_server_that_left_its_group_should_still_be_killed_and_quitting_not_wait() {
        let dir = scratch("escaped");
        // Joins its parent's process group, out of reach of a kill of its own, and stays.
        let (client, mut events) = Client::start(
            Path::new("/usr/bin/perl"),
            &["-e", "setpgrp(0, getpgrp(getppid())) or die; sleep 30"],
            &dir,
            &OsString::from("/bin:/usr/bin"),
        )
        .unwrap();
        let pid = i32::try_from(client.pid()).unwrap();
        thread::sleep(Duration::from_millis(200));
        client.shutdown();
        let (done, exited) = mpsc::channel();
        thread::spawn(move || {
            let event = block_on(async {
                while let Some(event) = events.next().await {
                    if let Event::Exited { status, .. } = event {
                        return Some(status);
                    }
                }
                None
            });
            let _ = done.send(event);
        });
        // Once it is being killed and reaped, quitting must not wait for it.
        thread::sleep(SHUTDOWN_WAIT + GRACE + Duration::from_millis(500));
        let asked = Instant::now();
        client.terminate();
        let quit_in = asked.elapsed();
        let exited = exited.recv_timeout(Duration::from_secs(10));
        assert_eq!(
            (quit_in < Duration::from_millis(100), exited, alive(pid)),
            (true, Ok(Some(None)), false)
        );
    }

    #[test]
    fn a_request_that_times_out_should_be_cancelled_and_not_wait() {
        let dir = scratch("timeout");
        let (client, _events, grandchild) = start_fake(&dir);
        let asked = Instant::now();
        let result = block_on(client.request_with(
            "textDocument/hover",
            json!({}),
            Duration::from_millis(100),
        ));
        let waited = asked.elapsed();
        let pending = lock(&client.shared.pending).as_ref().map(HashMap::len);
        client.shutdown();
        thread::sleep(Duration::from_millis(300));
        let cancelled = std::fs::read_to_string(grandchild.with_extension("pid.cancelled"));
        assert_eq!(
            (
                result.map_err(|err| err.code),
                waited < Duration::from_secs(5),
                pending,
                cancelled.is_ok_and(|text| text.contains(r#""id":1"#)),
            ),
            (Err(None), true, Some(0), true)
        );
    }

    #[test]
    fn a_dropped_request_should_be_cancelled() {
        let dir = scratch("dropped");
        let (client, _events, grandchild) = start_fake(&dir);
        drop(client.request_with("textDocument/hover", json!({}), Duration::from_secs(60)));
        let pending = lock(&client.shared.pending).as_ref().map(HashMap::len);
        // Answered after the cancel was written, so the server has read it by then.
        let _ = block_on(client.request("textDocument/formatting", json!({})));
        client.shutdown();
        let cancelled = std::fs::read_to_string(grandchild.with_extension("pid.cancelled"));
        assert_eq!(
            (
                pending,
                cancelled.is_ok_and(|text| text.contains("cancelRequest"))
            ),
            (Some(0), true)
        );
    }

    #[test]
    fn errors_should_carry_the_servers_code() {
        let dir = scratch("codes");
        let (client, _events, _) = start_fake(&dir);
        let with = block_on(client.request_with(
            "textDocument/formatting",
            json!({}),
            Duration::from_secs(10),
        ));
        let plain = block_on(client.request("textDocument/formatting", json!({})));
        client.shutdown();
        assert_eq!(
            (with.as_ref().map_err(RequestError::is_stale), plain),
            (Err(true), Err("modified".to_owned()))
        );
    }

    #[test]
    fn a_request_without_a_deadline_should_wait_for_its_answer() {
        let dir = scratch("no-deadline");
        let (client, _events, _) = start_fake(&dir);
        // Used to overflow the clock and panic.
        let result =
            block_on(client.request_with("textDocument/formatting", json!({}), Duration::MAX));
        client.shutdown();
        assert_eq!(result.map_err(|err| err.is_stale()), Err(true));
    }

    #[test]
    fn a_malformed_header_should_say_so_when_the_server_is_stopped() {
        let dir = scratch("header");
        let (_client, mut events) = Client::start(
            Path::new("/bin/sh"),
            &["-c", "printf 'Content-Length: many\r\n\r\n'; sleep 30"],
            &dir,
            &OsString::from("/bin:/usr/bin"),
        )
        .unwrap();
        let broken = block_on(async {
            while let Some(event) = events.next().await {
                if let Event::Exited { broken, .. } = event {
                    return broken;
                }
            }
            None
        });
        assert!(
            broken
                .as_deref()
                .is_some_and(|why| why.contains("invalid digit")),
            "{broken:?}"
        );
    }

    /// What the fake server read so far, one line per message: its method, and for a
    /// change, the document and version it brings and the text it carries.
    fn received(grandchild: &Path) -> Vec<String> {
        let log = std::fs::read_to_string(grandchild.with_extension("pid.log")).unwrap_or_default();
        log.lines()
            .map(|line| {
                let message: Value = serde_json::from_str(line).unwrap();
                let method = message["method"].as_str().unwrap_or_default();
                let doc = &message["params"]["textDocument"];
                match method {
                    "textDocument/didChange" => format!(
                        "change {} {} {}",
                        doc["uri"].as_str().unwrap(),
                        doc["version"],
                        message["params"]["contentChanges"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|change| change["text"].as_str().unwrap())
                            .collect::<Vec<_>>()
                            .join("|")
                    ),
                    _ => method.to_owned(),
                }
            })
            .collect()
    }

    #[test]
    fn whole_text_changes_should_settle_into_one_sent_before_what_follows() {
        let dir = scratch("settle");
        // Held far longer than the sends below take even on a loaded machine: only the
        // request lets the changes go, so what goes and in what order is all the test sees.
        let settle = Settle {
            quiet: Duration::from_secs(60),
            max: Duration::from_secs(60),
        };
        let (client, _events, grandchild) = start_fake_settling(&dir, settle);
        client.change_whole("file:///a", 1, Rope::from("a1"));
        client.change_whole("file:///b", 1, Rope::from("b1"));
        client.change_whole("file:///a", 2, Rope::from("a2"));
        client.change_whole("file:///a", 3, Rope::from("a3"));
        // Asked at once, about the text just typed: the server must have that text first.
        let _ = block_on(client.request("textDocument/formatting", json!({})));
        let sent = received(&grandchild);
        client.shutdown();
        assert_eq!(
            sent,
            [
                "change file:///a 3 a3",
                "change file:///b 1 b1",
                "textDocument/formatting"
            ]
        );
    }

    #[test]
    fn a_held_change_should_go_once_typing_pauses_or_runs_on() {
        let dir = scratch("pause");
        let (client, _events, grandchild) = start_fake(&dir);
        let typed = Instant::now();
        client.change_whole("file:///a", 1, Rope::from("x"));
        let mut waited = None;
        while typed.elapsed() < Duration::from_secs(5) {
            if !received(&grandchild).is_empty() {
                waited = Some(typed.elapsed());
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        // Typing without a pause: changes faster than SETTLE still go out within SETTLE_MAX.
        let typing = Instant::now();
        let mut version = 2;
        while typing.elapsed() < SETTLE_MAX * 2 {
            client.change_whole("file:///a", version, Rope::from(format!("x{version}")));
            version += 1;
            thread::sleep(SETTLE / 3);
        }
        let during = received(&grandchild).len();
        client.shutdown();
        assert!(
            waited.is_some_and(|waited| waited >= SETTLE && waited < Duration::from_secs(5)),
            "{waited:?}"
        );
        assert!(during >= 2, "{during}");
    }

    #[test]
    fn incremental_changes_should_all_be_sent_in_order() {
        let dir = scratch("incremental");
        let (client, _events, grandchild) = start_fake(&dir);
        let change = |version: i64, text: &str| {
            json!({"textDocument": {"uri": "file:///a", "version": version},
                "contentChanges": [{"range": {"start": {"line": 0, "character": 0},
                    "end": {"line": 0, "character": 0}}, "text": text}]})
        };
        client.notify("textDocument/didChange", change(1, "a"));
        client.notify("textDocument/didChange", change(2, "b"));
        let _ = block_on(client.request("textDocument/formatting", json!({})));
        let sent = received(&grandchild);
        client.shutdown();
        assert_eq!(
            sent,
            [
                "change file:///a 1 a",
                "change file:///a 2 b",
                "textDocument/formatting"
            ]
        );
    }

    #[test]
    fn a_server_that_dies_should_fail_what_is_waiting() {
        let dir = scratch("dies");
        let (client, _events) = Client::start(
            Path::new("/bin/sh"),
            &["-c", "exit 3"],
            &dir,
            &OsString::from("/bin:/usr/bin"),
        )
        .unwrap();
        let result = block_on(client.request("initialize", json!({})));
        assert_eq!(result, Err(STOPPED.to_owned()));
    }
}
