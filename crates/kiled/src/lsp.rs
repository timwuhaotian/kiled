//! The window's language servers: one per server and project root, started when the first
//! file in its language opens, and ended when the window closes (DESIGN.md §6). One that
//! crashed or wasn't found is tried again when a file of its own opens, or when asked.
//!
//! Editors call in with what a message needs; this never reads an editor while the editor
//! is calling it, only from its own tasks (a server finishing `initialize`, an event).

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
    pin::pin,
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{
    StreamExt,
    future::{self, Either},
};
use gpui::{AppContext as _, Context, EventEmitter, SharedString, Task, WeakEntity};
use kiled_core::{
    document::LspChange,
    language::{self, Language},
    lsp::{
        Client, Event, Request, find_program, find_server, login_path,
        protocol::{self, TextSync},
        root_for, server_path,
    },
};
use ropey::Rope;
use serde_json::{Value, json};

use crate::{editor::Editor, settings::Settings};

/// A server, as the window knows it. It stays the same across restarts, and isn't reused
/// once the server is gone from the list, so one an editor kept from before names nothing.
pub type ServerId = usize;

/// How long a server has to answer `initialize` before it is given up on.
const INITIALIZE_WAIT: Duration = Duration::from_secs(30);

/// How long a dead server is left before the window coming back tries it again: switching
/// windows back and forth shouldn't start a missing server's lookup each time.
const RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// What the servers say that the window shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LspEvent {
    /// A server's error or warning for the user.
    Message(SharedString),
}

/// Where a server is in its life.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// Waiting for the login shell's `PATH` to find it.
    Waiting,
    /// Started; `initialize` not yet answered.
    Starting,
    Running,
    /// Not installed; says how to install it.
    Missing(SharedString),
    /// Failed to start, or exited; says why.
    Failed(SharedString),
}

struct Server {
    id: ServerId,
    /// Counts its starts: what an earlier start's tasks report is about a process that is
    /// gone, and is dropped.
    generation: u64,
    /// The servers that can serve these documents, the preferred first.
    candidates: Vec<&'static language::Server>,
    /// The one that does: the first installed, once looked for.
    spec: &'static language::Server,
    root: PathBuf,
    /// The root, when it is the folder the user opened: only then may the project's own
    /// install of the server be run.
    project: Option<PathBuf>,
    state: State,
    client: Option<Arc<Client>>,
    caps: protocol::Capabilities,
    /// Open documents it serves, by editor and URI.
    docs: Vec<(WeakEntity<Editor>, String)>,
    /// Work in progress (`$/progress`), by token.
    progress: BTreeMap<String, String>,
    /// Reads what the server sends; dropped with the server.
    events_task: Option<Task<()>>,
    /// When [`Lsp::retry_dead`] last tried it.
    last_retry: Option<Instant>,
}

pub struct Lsp {
    /// `PATH` to find and run servers with; `None` until the login shell answered.
    path: Option<OsString>,
    looking_up_path: Option<Task<()>>,
    servers: Vec<Server>,
    /// The id the next server gets.
    next_id: ServerId,
}

impl Server {
    /// Crashed, or not found: worth another try.
    fn is_dead(&self) -> bool {
        matches!(self.state, State::Missing(_) | State::Failed(_))
    }
}

impl EventEmitter<LspEvent> for Lsp {}

impl Lsp {
    pub fn new(_: &mut Context<Self>) -> Self {
        Self {
            path: None,
            looking_up_path: None,
            servers: Vec::new(),
            next_id: 0,
        }
    }

    /// Where server `id` is in the list.
    fn index(&self, id: ServerId) -> Option<usize> {
        self.servers.iter().position(|server| server.id == id)
    }

    /// Asks the login shell for `PATH` once, then starts the servers waiting for it.
    fn look_up_path(&mut self, cx: &mut Context<Self>) {
        if self.path.is_some() || self.looking_up_path.is_some() {
            return;
        }
        let lookup = cx.background_spawn(async move { server_path(login_path().as_deref()) });
        self.looking_up_path = Some(cx.spawn(async move |this, cx| {
            let path = lookup.await;
            let _ = this.update(cx, |this, cx| {
                this.path = Some(path);
                this.looking_up_path = None;
                for index in 0..this.servers.len() {
                    if this.servers[index].state == State::Waiting {
                        this.start(index, cx);
                    }
                }
            });
        }));
    }

    /// Registers an open document with the server for its language and root, starting the
    /// server if this is its first. `None` when the language has no server, or it is off.
    #[expect(clippy::too_many_arguments, reason = "what didOpen needs, passed in")]
    pub fn attach(
        &mut self,
        editor: WeakEntity<Editor>,
        language: &'static Language,
        path: &Path,
        folder: Option<&Path>,
        version: i64,
        rope: &Rope,
        cx: &mut Context<Self>,
    ) -> Option<ServerId> {
        let settings = cx.global::<Settings>();
        let candidates: Vec<&'static language::Server> = language
            .servers()
            .filter(|server| !settings.servers.get(server.name).is_some_and(Vec::is_empty))
            .collect();
        let spec = *candidates.first()?;
        let root = root_for(path, folder, spec.root_markers);
        // `root_for` picks the open folder whenever it holds the file.
        let project = folder.filter(|folder| *folder == root).map(Path::to_owned);
        let uri = protocol::uri_of(path);
        let same = |server: &Server| server.candidates[0].name == spec.name && server.root == root;
        let index = if let Some(index) = self.servers.iter().position(same) {
            let server = &mut self.servers[index];
            server.candidates = candidates;
            server.project = project;
            // One that crashed or wasn't found is tried again, in place: its documents (this
            // one too) are opened in it once it is up.
            if server.is_dead() {
                server.docs.push((editor, uri));
                self.revive(index, cx);
                cx.notify();
                return Some(self.servers[index].id);
            }
            index
        } else {
            let id = self.next_id;
            self.next_id += 1;
            self.servers.push(Server {
                id,
                generation: 0,
                candidates,
                spec,
                root,
                project,
                state: State::Waiting,
                client: None,
                caps: protocol::Capabilities::default(),
                docs: Vec::new(),
                progress: BTreeMap::new(),
                events_task: None,
                last_retry: None,
            });
            let index = self.servers.len() - 1;
            if self.path.is_some() {
                self.start(index, cx);
            } else {
                self.look_up_path(cx);
            }
            index
        };
        let server = &mut self.servers[index];
        if server.state == State::Running
            && let Some(client) = &server.client
        {
            client.notify(
                "textDocument/didOpen",
                protocol::did_open(&uri, language.lsp_id, version, &rope.to_string()),
            );
        }
        server.docs.push((editor, uri));
        cx.notify();
        Some(server.id)
    }

    /// Starts server `index` again, keeping its documents: a running one is shut down
    /// first. Waits for `PATH` if it isn't known yet.
    fn revive(&mut self, index: usize, cx: &mut Context<Self>) {
        let server = &mut self.servers[index];
        // A live one's problems would otherwise stay: the exit that clears them is never
        // heard, its reader being dropped below. A dead one's were cleared when it died.
        if matches!(server.state, State::Starting | State::Running) {
            for (editor, _) in &server.docs {
                let _ = editor.update(cx, |editor, cx| {
                    editor.set_diagnostics(Vec::new(), None, cx);
                });
            }
        }
        if let Some(client) = server.client.take() {
            client.shutdown();
        }
        // What the old process still sends is about a server that is gone.
        server.events_task = None;
        server.caps = protocol::Capabilities::default();
        server.progress.clear();
        server.state = State::Waiting;
        if self.path.is_some() {
            self.start(index, cx);
        } else {
            self.look_up_path(cx);
        }
    }

    /// Restarts the servers named `name` (as `[servers]` and the status bar name them), or
    /// every server: for one that is stuck, or was just installed or configured.
    pub fn restart(&mut self, name: Option<&str>, cx: &mut Context<Self>) {
        for index in 0..self.servers.len() {
            let server = &self.servers[index];
            if name.is_none_or(|name| server.spec.name == name || server.candidates[0].name == name)
            {
                self.revive(index, cx);
            }
        }
        cx.notify();
    }

    /// Restarts server `id`: the one serving the file in front.
    pub fn restart_id(&mut self, id: ServerId, cx: &mut Context<Self>) {
        if let Some(index) = self.index(id) {
            self.revive(index, cx);
            cx.notify();
        }
    }

    /// Tries again every server that crashed or wasn't found (for a window coming back to
    /// the front: the user may have installed one meanwhile). One with no files open is
    /// left be, and each is tried at most once per [`RETRY_INTERVAL`].
    pub fn retry_dead(&mut self, cx: &mut Context<Self>) {
        self.retry_dead_at(Instant::now(), cx);
    }

    fn retry_dead_at(&mut self, now: Instant, cx: &mut Context<Self>) {
        for index in 0..self.servers.len() {
            let server = &mut self.servers[index];
            let due = server
                .last_retry
                .is_none_or(|last| now.saturating_duration_since(last) >= RETRY_INTERVAL);
            if server.is_dead() && !server.docs.is_empty() && due {
                server.last_retry = Some(now);
                self.revive(index, cx);
            }
        }
        cx.notify();
    }

    /// The document is closed.
    pub fn detach(&mut self, id: ServerId, editor: &WeakEntity<Editor>, uri: &str) {
        let Some(server) = self.servers.iter_mut().find(|server| server.id == id) else {
            return;
        };
        server.docs.retain(|(open, _)| open != editor);
        if server.state == State::Running
            && let Some(client) = &server.client
        {
            client.notify("textDocument/didClose", protocol::document(uri));
        }
    }

    fn running(&self, id: ServerId) -> Option<&Server> {
        self.servers
            .iter()
            .find(|server| server.id == id && server.state == State::Running)
    }

    /// The document changed; `rope` is its text now, for a server that wants it whole. Such
    /// a server is sent it after a short pause in typing, or before whatever is sent next
    /// (see [`Client::change_whole`]), and turned into JSON off this thread.
    pub fn did_change(
        &self,
        id: ServerId,
        uri: &str,
        version: i64,
        changes: &[LspChange],
        rope: &Rope,
    ) {
        let Some(server) = self.running(id) else {
            return;
        };
        let Some(client) = &server.client else {
            return;
        };
        match server.caps.sync {
            // It reads the files itself, if it cares at all.
            TextSync::None => {}
            // A rope clone shares its text: copying it out is the writer thread's work.
            TextSync::Full => client.change_whole(uri, version, rope.clone()),
            // Every edit counts, in order: nothing is held back or replaced.
            TextSync::Incremental => client.notify(
                "textDocument/didChange",
                protocol::did_change(uri, version, changes, None),
            ),
        }
    }

    /// The document was saved as `rope`, which goes along for a server that asked for it
    /// (`includeText`).
    pub fn did_save_text(&self, id: ServerId, uri: &str, rope: &Rope) {
        let Some(server) = self.running(id) else {
            return;
        };
        if let Some(client) = &server.client {
            let text = server.caps.save_text.then(|| rope.to_string());
            client.notify(
                "textDocument/didSave",
                protocol::did_save(uri, text.as_deref()),
            );
        }
    }

    /// Sends a request to a running server that is given up on after `timeout` (never, for
    /// [`Duration::MAX`]), or when the returned future is dropped, the server told either way.
    pub fn request_with(
        &self,
        id: ServerId,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Option<Request> {
        let client = self.running(id)?.client.as_ref()?;
        Some(client.request_with(method, params, timeout))
    }

    /// What a running server can do.
    pub fn capabilities(&self, id: ServerId) -> Option<&protocol::Capabilities> {
        self.running(id).map(|server| &server.caps)
    }

    /// What the status bar says about a server, and whether it is a failure: one that isn't
    /// installed is a hint, not a failure.
    pub fn status(&self, id: ServerId) -> Option<(SharedString, bool)> {
        let server = self.servers.iter().find(|server| server.id == id)?;
        let name = server.spec.name;
        Some(match &server.state {
            State::Waiting | State::Starting => (format!("{name}: starting…").into(), false),
            State::Running => match server.progress.values().next() {
                Some(progress) => (format!("{name}: {progress}").into(), false),
                None => (name.into(), false),
            },
            State::Missing(how) => (format!("{name}: {how}").into(), false),
            State::Failed(why) => (format!("{name}: {why}").into(), true),
        })
    }

    /// Ends every server politely, for a folder that closes, and forgets them: the next
    /// folder's files start their own.
    pub fn stop_all(&mut self, cx: &mut Context<Self>) {
        for server in self.servers.drain(..) {
            if let Some(client) = &server.client {
                client.shutdown();
            }
        }
        cx.notify();
    }

    /// For quitting, when nothing can wait: every server and what it started get SIGTERM.
    pub fn terminate_all(&self) {
        for client in self
            .servers
            .iter()
            .filter_map(|server| server.client.as_ref())
        {
            client.terminate();
        }
    }

    fn start(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let settings = cx.global::<Settings>();
        let server = &mut self.servers[index];
        server.generation += 1;
        let (id, generation) = (server.id, server.generation);
        // The first candidate installed: a `[servers]` command as written, else `PATH`,
        // else the open folder's own npm install.
        let found = server.candidates.iter().find_map(|spec| {
            let (program, args) = match settings.servers.get(spec.name) {
                Some(command) => (
                    find_program(command.first()?, &path)?,
                    command.iter().skip(1).cloned().collect(),
                ),
                None => (
                    find_server(spec, server.project.as_deref(), &path)?,
                    spec.args
                        .iter()
                        .map(|arg| (*arg).to_owned())
                        .collect::<Vec<_>>(),
                ),
            };
            Some((*spec, program, args))
        });
        let Some((spec, program, args)) = found else {
            let first = server.candidates[0];
            server.state =
                State::Missing(format!("not found; install with `{}`", first.install).into());
            cx.notify();
            return;
        };
        server.spec = spec;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (client, mut events) = match Client::start(&program, &args, &server.root, &path) {
            Ok(started) => started,
            Err(err) => {
                server.state =
                    State::Failed(format!("couldn't start {}: {err}", program.display()).into());
                cx.notify();
                return;
            }
        };
        let client = Arc::new(client);
        server.client = Some(Arc::clone(&client));
        server.state = State::Starting;
        server.events_task = Some(cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this
                    .update(cx, |this, cx| this.on_event(id, generation, event, cx))
                    .is_err()
                {
                    break;
                }
            }
        }));
        let initialize = client.request(
            "initialize",
            protocol::initialize(&server.root, spec.initialization_options()),
        );
        let timeout = cx.background_executor().timer(INITIALIZE_WAIT);
        cx.spawn(async move |this, cx| {
            let result = match future::select(pin!(initialize), timeout).await {
                Either::Left((result, _)) => result,
                Either::Right(_) => {
                    Err(format!("didn't answer in {} s", INITIALIZE_WAIT.as_secs()))
                }
            };
            let _ = this.update(cx, |this, cx| this.initialized(id, generation, result, cx));
        })
        .detach();
        cx.notify();
    }

    /// Where server `id` is in the list, if its start number `generation` is still the one
    /// running.
    fn current(&mut self, id: ServerId, generation: u64) -> Option<usize> {
        self.index(id)
            .filter(|index| self.servers[*index].generation == generation)
    }

    fn initialized(
        &mut self,
        id: ServerId,
        generation: u64,
        result: Result<Value, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.current(id, generation) else {
            return;
        };
        let server = &mut self.servers[index];
        let Some(client) = server.client.clone() else {
            return;
        };
        match result {
            Ok(value) => {
                if let Some(encoding) = protocol::unsupported_encoding(&value) {
                    log::warn!(
                        "{} uses {encoding} positions, not the UTF-16 Kiled asked for: \
                         places on lines with non-ASCII text will be off",
                        server.spec.name
                    );
                }
                server.caps = protocol::capabilities(&value);
                client.notify("initialized", json!({}));
                server.state = State::Running;
                for (editor, _) in &server.docs {
                    let Some(editor) = editor.upgrade() else {
                        continue;
                    };
                    if let Some((uri, language, version, text)) = editor.read(cx).lsp_document() {
                        client.notify(
                            "textDocument/didOpen",
                            protocol::did_open(&uri, language, version, &text),
                        );
                    }
                }
            }
            // One that stopped is explained by its exit, which follows; one still running
            // is stopped.
            Err(err) => {
                if !client.is_closed() {
                    server.state = State::Failed(err.into());
                    server.client = None;
                }
            }
        }
        self.pull_all(index, cx);
        cx.notify();
    }

    /// Has every document a server serves ask it for problems, once this update is over:
    /// asking reads the server list, which is in use until then.
    fn pull_all(&self, index: usize, cx: &mut Context<Self>) {
        let editors: Vec<WeakEntity<Editor>> = self.servers[index]
            .docs
            .iter()
            .map(|(editor, _)| editor.clone())
            .collect();
        cx.spawn(async move |_, cx| {
            for editor in editors {
                let _ = editor.update(cx, Editor::pull_diagnostics);
            }
        })
        .detach();
    }

    fn on_event(&mut self, id: ServerId, generation: u64, event: Event, cx: &mut Context<Self>) {
        let Some(index) = self.current(id, generation) else {
            return;
        };
        let server = &mut self.servers[index];
        match event {
            Event::Notification { method, params } => match method.as_str() {
                "textDocument/publishDiagnostics" => {
                    let Some((uri, list)) = protocol::diagnostics(&params) else {
                        return;
                    };
                    // A server told of no changes (sync kind 0) only knows the version it
                    // was opened with, which the editor has long moved past: its problems
                    // are taken whatever version they name, or they'd never show.
                    let version = params["version"]
                        .as_i64()
                        .filter(|_| server.caps.sync != TextSync::None);
                    // Matched by the file named, not the spelling: a server may encode a
                    // path's `+` or `@` where Kiled didn't, or the other way round.
                    for (editor, open) in &server.docs {
                        if protocol::same_file(open, &uri) {
                            let list = list.clone();
                            let _ = editor.update(cx, |editor, cx| {
                                editor.set_diagnostics(list, version, cx);
                            });
                        }
                    }
                }
                "$/progress" => {
                    let token = match &params["token"] {
                        Value::String(token) => token.clone(),
                        token => token.to_string(),
                    };
                    let value = &params["value"];
                    if value["kind"] == "end" {
                        server.progress.remove(&token);
                    } else {
                        let title = value["title"]
                            .as_str()
                            .map(str::to_owned)
                            .or_else(|| server.progress.get(&token).cloned())
                            .unwrap_or_default();
                        let title = title.split(" (").next().unwrap_or_default().to_owned();
                        let detail = match value["percentage"].as_u64() {
                            Some(percent) => format!("{title} {percent}%"),
                            None => title,
                        };
                        server.progress.insert(token, detail);
                    }
                    cx.notify();
                }
                "window/showMessage" if params["type"].as_u64().is_some_and(|kind| kind <= 2) => {
                    if let Some(message) = params["message"].as_str() {
                        cx.emit(LspEvent::Message(
                            format!("{}: {message}", server.spec.name).into(),
                        ));
                    }
                }
                "workspace/diagnostic/refresh" => self.pull_all(index, cx),
                "window/logMessage" => {
                    log::debug!("{}: {}", server.spec.name, params["message"]);
                }
                _ => {}
            },
            Event::Exited {
                status,
                stderr,
                broken,
            } => {
                server.client = None;
                server.progress.clear();
                // A server stopped on purpose keeps the reason it was.
                if matches!(server.state, State::Starting | State::Running) {
                    let last = stderr.lines().last().unwrap_or_default().trim();
                    let mut why = match (&broken, status) {
                        (Some(err), _) => format!("sent a message Kiled can't read ({err})"),
                        (None, Some(code)) => format!("exited ({code})"),
                        (None, None) => "was killed".to_owned(),
                    };
                    if broken.is_none() && !last.is_empty() {
                        why.push_str(": ");
                        why.push_str(last);
                    }
                    // One that never got going is most likely not installed (a rustup proxy
                    // without its component, a broken npm link). The hint goes first: the
                    // status bar cuts long text off at its end.
                    if server.state == State::Starting && broken.is_none() {
                        why = format!(
                            "didn't start, install with `{}` ({why})",
                            server.spec.install
                        );
                    }
                    server.state = State::Failed(why.into());
                }
                for (editor, _) in &server.docs {
                    let _ = editor.update(cx, |editor, cx| {
                        editor.set_diagnostics(Vec::new(), None, cx);
                    });
                }
                cx.notify();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;

    /// A window's servers, with one for `name` that hasn't started.
    fn lsp_with(name: &str, state: State, cx: &mut TestAppContext) -> gpui::Entity<Lsp> {
        let spec = language::SERVERS
            .iter()
            .find(|server| server.name == name)
            .unwrap();
        cx.new(|cx| {
            let mut lsp = Lsp::new(cx);
            lsp.path = Some("/bin:/usr/bin".into());
            lsp.next_id = 1;
            lsp.servers.push(Server {
                id: 0,
                generation: 0,
                project: None,
                candidates: vec![spec],
                spec,
                root: std::env::temp_dir(),
                state,
                client: None,
                caps: protocol::Capabilities::default(),
                docs: Vec::new(),
                progress: BTreeMap::new(),
                events_task: None,
                last_retry: None,
            });
            lsp
        })
    }

    #[gpui::test]
    fn a_server_that_never_answers_should_be_stopped_and_keep_saying_why(cx: &mut TestAppContext) {
        let mut settings = Settings::default();
        settings
            .servers
            .insert("taplo".into(), vec!["/bin/sleep".into(), "5".into()]);
        cx.update(|cx| cx.set_global(settings));
        let lsp = lsp_with("taplo", State::Waiting, cx);
        lsp.update(cx, |lsp, cx| lsp.start(0, cx));
        let started = lsp.read_with(cx, |lsp, _| lsp.servers[0].state.clone());
        cx.executor()
            .advance_clock(INITIALIZE_WAIT + Duration::from_secs(1));
        cx.run_until_parked();
        lsp.update(cx, |lsp, cx| {
            lsp.on_event(
                0,
                1,
                Event::Exited {
                    status: None,
                    stderr: String::new(),
                    broken: None,
                },
                cx,
            );
        });
        let (state, running) = lsp.read_with(cx, |lsp, _| {
            (
                lsp.servers[0].state.clone(),
                lsp.servers[0].client.is_some(),
            )
        });
        assert_eq!(
            (started, state, running),
            (
                State::Starting,
                State::Failed("didn't answer in 30 s".into()),
                false
            )
        );
    }

    #[gpui::test]
    fn a_server_that_isnt_installed_should_say_so_without_failing(cx: &mut TestAppContext) {
        let mut settings = Settings::default();
        settings
            .servers
            .insert("taplo".into(), vec!["kiled-no-such-server".into()]);
        cx.update(|cx| cx.set_global(settings));
        let lsp = lsp_with("taplo", State::Waiting, cx);
        lsp.update(cx, |lsp, cx| lsp.start(0, cx));
        let (state, status) =
            lsp.read_with(cx, |lsp, _| (lsp.servers[0].state.clone(), lsp.status(0)));
        let install = language::SERVERS
            .iter()
            .find(|server| server.name == "taplo")
            .unwrap()
            .install;
        assert_eq!(
            (state, status),
            (
                State::Missing(format!("not found; install with `{install}`").into()),
                Some((
                    format!("taplo: not found; install with `{install}`").into(),
                    false
                ))
            )
        );
    }

    #[gpui::test]
    fn a_server_that_exits_while_starting_should_say_how_to_install_it(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(Settings::default()));
        let lsp = lsp_with("rust-analyzer", State::Starting, cx);
        lsp.update(cx, |lsp, cx| {
            lsp.on_event(
                0,
                0,
                Event::Exited {
                    status: Some(1),
                    stderr: "error: Unknown binary 'rust-analyzer'".into(),
                    broken: None,
                },
                cx,
            );
        });
        assert_eq!(
            lsp.read_with(cx, |lsp, _| lsp.servers[0].state.clone()),
            State::Failed(
                "didn't start, install with `rustup component add rust-analyzer` \
                 (exited (1): error: Unknown binary 'rust-analyzer')"
                    .into()
            )
        );
    }

    /// A TOML file under a fresh folder, an editor showing it, and that editor's servers,
    /// set to look for a `taplo` that isn't there (so nothing starts).
    fn toml_editor<'a>(
        name: &str,
        cx: &'a mut TestAppContext,
    ) -> (
        PathBuf,
        gpui::Entity<Editor>,
        gpui::Entity<Lsp>,
        &'a mut gpui::VisualTestContext,
    ) {
        let dir = std::env::temp_dir().join(format!("kiled-lsp-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.toml");
        let (editor, cx) = crate::editor::tests::editor_with("", file.to_str(), cx);
        let mut settings = Settings::default();
        settings
            .servers
            .insert("taplo".into(), vec!["kiled-no-such-server".into()]);
        cx.update(|_, cx| cx.set_global(settings));
        let lsp = editor.read_with(cx, |editor, _| editor.lsp.clone());
        lsp.update(cx, |lsp, _| lsp.path = Some("/bin:/usr/bin".into()));
        (dir, editor, lsp, cx)
    }

    fn attach(
        lsp: &gpui::Entity<Lsp>,
        editor: &gpui::Entity<Editor>,
        path: &Path,
        folder: &Path,
        cx: &mut gpui::VisualTestContext,
    ) -> Option<ServerId> {
        let toml = language::for_path(path).unwrap();
        let weak = editor.downgrade();
        lsp.update(cx, |lsp, cx| {
            lsp.attach(weak, toml, path, Some(folder), 0, &Rope::new(), cx)
        })
    }

    #[gpui::test]
    fn attach_after_stop_all_should_reuse_one_server(cx: &mut TestAppContext) {
        let (dir, editor, lsp, cx) = toml_editor("reuse", cx);
        let file = dir.join("a.toml");
        let first = attach(&lsp, &editor, &file, &dir, cx);
        lsp.update(cx, Lsp::stop_all);
        let after_stop = lsp.read_with(cx, |lsp, _| lsp.servers.len());
        let second = attach(&lsp, &editor, &file, &dir, cx);
        let third = attach(&lsp, &editor, &dir.join("b.toml"), &dir, cx);
        let (count, docs, state) = lsp.read_with(cx, |lsp, _| {
            (
                lsp.servers.len(),
                lsp.servers[0].docs.len(),
                lsp.servers[0].state.clone(),
            )
        });
        // The stopped server is gone; the one after it was missing, and is looked for again
        // (not doubled) when the next file opens.
        assert_eq!(
            (after_stop, count, docs, matches!(state, State::Missing(_))),
            (0, 1, 2, true)
        );
        assert!(first.is_some() && second == third && first != second);
        lsp.update(cx, |lsp, _| assert_eq!(lsp.status(first.unwrap()), None));
    }

    #[gpui::test]
    fn a_dead_server_should_be_tried_again_and_restarted_in_place(cx: &mut TestAppContext) {
        let (dir, editor, lsp, cx) = toml_editor("retry", cx);
        let file = dir.join("a.toml");
        let id = attach(&lsp, &editor, &file, &dir, cx).unwrap();
        // Installed meanwhile: `[servers]` now names a program that exists.
        let mut settings = Settings::default();
        settings
            .servers
            .insert("taplo".into(), vec!["/bin/sleep".into(), "5".into()]);
        cx.update(|_, cx| cx.set_global(settings));
        lsp.update(cx, Lsp::retry_dead);
        let retried = lsp.read_with(cx, |lsp, _| {
            (
                lsp.servers.len(),
                lsp.servers[0].id,
                lsp.servers[0].state.clone(),
            )
        });
        lsp.update(cx, |lsp, cx| lsp.restart(Some("taplo"), cx));
        let restarted = lsp.read_with(cx, |lsp, _| {
            (lsp.servers[0].generation, lsp.servers[0].docs.len())
        });
        lsp.update(cx, Lsp::stop_all);
        assert_eq!((retried, restarted), ((1, id, State::Starting), (3, 1)));
    }

    #[gpui::test]
    fn a_dead_server_should_be_retried_only_with_files_open_and_not_too_often(
        cx: &mut TestAppContext,
    ) {
        let (dir, editor, lsp, cx) = toml_editor("retry-throttle", cx);
        attach(&lsp, &editor, &dir.join("a.toml"), &dir, cx).unwrap();
        // A second, missing one with no file open any more.
        lsp.update(cx, |lsp, _| {
            let mut unused = running_server(9, &editor, TextSync::Full);
            unused.state = State::Missing("not found".into());
            unused.docs.clear();
            lsp.servers.push(unused);
        });
        let starts = |lsp: &gpui::Entity<Lsp>, cx: &mut gpui::VisualTestContext| {
            lsp.read_with(cx, |lsp, _| {
                (lsp.servers[0].generation, lsp.servers[1].generation)
            })
        };
        let now = Instant::now();
        let mut seen = vec![starts(&lsp, cx)];
        for later in [0, 10, RETRY_INTERVAL.as_secs() + 1] {
            lsp.update(cx, |lsp, cx| {
                lsp.retry_dead_at(now + Duration::from_secs(later), cx);
            });
            seen.push(starts(&lsp, cx));
        }
        assert_eq!(seen, [(1, 1), (2, 1), (2, 1), (3, 1)]);
    }

    #[gpui::test]
    fn restarting_by_id_should_restart_only_that_server(cx: &mut TestAppContext) {
        let (_dir, editor, lsp, cx) = toml_editor("restart-id", cx);
        lsp.update(cx, |lsp, _| {
            lsp.servers.push(running_server(7, &editor, TextSync::Full));
            lsp.servers.push(running_server(8, &editor, TextSync::Full));
        });
        lsp.update(cx, |lsp, cx| lsp.restart_id(8, cx));
        let generations = lsp.read_with(cx, |lsp, _| {
            lsp.servers
                .iter()
                .map(|server| server.generation)
                .collect::<Vec<_>>()
        });
        assert_eq!(generations, [1, 2]);
    }

    #[gpui::test]
    fn diagnostics_should_reach_a_file_however_its_uri_is_spelled(cx: &mut TestAppContext) {
        let (_dir, editor, lsp, cx) = toml_editor("uri", cx);
        lsp.update(cx, |lsp, _| {
            lsp.servers.push(Server {
                id: 7,
                generation: 1,
                candidates: vec![&language::SERVERS[5]],
                spec: &language::SERVERS[5],
                root: PathBuf::from("/a+b"),
                project: None,
                state: State::Running,
                client: None,
                caps: protocol::Capabilities::default(),
                docs: vec![(editor.downgrade(), protocol::uri_of(Path::new("/a+b/x.rs")))],
                progress: BTreeMap::new(),
                events_task: None,
                last_retry: None,
            });
        });
        let range = json!({"start": {"line": 0, "character": 0},
            "end": {"line": 0, "character": 0}});
        lsp.update(cx, |lsp, cx| {
            lsp.on_event(
                7,
                1,
                Event::Notification {
                    method: "textDocument/publishDiagnostics".into(),
                    params: json!({"uri": "file:///a%2Bb/x.rs",
                        "diagnostics": [{"range": range, "message": "bad"}]}),
                },
                cx,
            );
        });
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.doc.diagnostics().len()),
            1
        );
    }

    /// A running server `id` serving `editor`'s file, with no process behind it.
    fn running_server(id: ServerId, editor: &gpui::Entity<Editor>, sync: TextSync) -> Server {
        let spec = language::SERVERS
            .iter()
            .find(|server| server.name == "taplo")
            .unwrap();
        Server {
            id,
            generation: 1,
            candidates: vec![spec],
            spec,
            root: PathBuf::from("/x"),
            project: None,
            state: State::Running,
            client: None,
            caps: protocol::Capabilities {
                sync,
                ..protocol::Capabilities::default()
            },
            docs: vec![(editor.downgrade(), protocol::uri_of(Path::new("/x/a.toml")))],
            progress: BTreeMap::new(),
            events_task: None,
            last_retry: None,
        }
    }

    /// A server that writes each message it reads to the file it is given, one per line,
    /// and answers every request with `null`.
    const LOGGING_SERVER: &str = r#"
reply() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r line; do
  case "$line" in
    Content-Length:*) len=${line#Content-Length: }; len=${len%$'\r'} ;;
    $'\r') body=$(dd bs=1 count="$len" 2>/dev/null)
      printf '%s\n' "$body" >> "$1"
      case "$body" in
        *'"id":'*) id=${body#*'"id":'}; id=${id%%[,\}]*}
          reply '{"jsonrpc":"2.0","id":'"$id"',"result":null}' ;;
      esac ;;
  esac
done
"#;

    #[gpui::test]
    fn a_request_should_reach_the_server_after_the_changes_before_it(cx: &mut TestAppContext) {
        let (dir, editor, lsp, cx) = toml_editor("ordering", cx);
        let script = dir.join("server.sh");
        std::fs::write(&script, LOGGING_SERVER).unwrap();
        let log = dir.join("received.log");
        let _ = std::fs::remove_file(&log);
        let start = || {
            Arc::new(
                Client::start(
                    Path::new("/bin/bash"),
                    &[script.to_str().unwrap(), log.to_str().unwrap()],
                    &dir,
                    &OsString::from("/bin:/usr/bin"),
                )
                .unwrap()
                .0,
            )
        };
        let whole = running_server(7, &editor, TextSync::Full);
        let edits = running_server(8, &editor, TextSync::Incremental);
        let client = start();
        lsp.update(cx, |lsp, _| {
            lsp.servers.push(Server {
                client: Some(Arc::clone(&client)),
                ..whole
            });
            lsp.servers.push(Server {
                client: Some(Arc::clone(&client)),
                ..edits
            });
        });
        let at = kiled_core::document::Position {
            line: 0,
            character: 0,
        };
        let request = lsp.update(cx, |lsp, _| {
            // Typed fast: the whole-text server needs only the last text; the incremental one
            // every edit.
            for (version, text) in [(1, "a"), (2, "ab"), (3, "abc")] {
                lsp.did_change(7, "file:///x/a.toml", version, &[], &Rope::from(text));
            }
            for (version, text) in [(1, "a"), (2, "b")] {
                let change = LspChange {
                    start: at,
                    end: at,
                    text: text.to_owned(),
                };
                lsp.did_change(8, "file:///x/b.toml", version, &[change], &Rope::new());
            }
            // Completion at once: it must not overtake the text it is about.
            lsp.request_with(7, "textDocument/completion", json!({}), Duration::MAX)
        });
        let _ = futures::executor::block_on(request.unwrap());
        let sent: Vec<(String, String)> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|line| {
                let message: Value = serde_json::from_str(line).unwrap();
                let changes = message["params"]["contentChanges"]
                    .as_array()
                    .map(|changes| {
                        changes
                            .iter()
                            .map(|change| change["text"].as_str().unwrap().to_owned())
                            .collect::<Vec<_>>()
                            .join("|")
                    });
                let uri = message["params"]["textDocument"]["uri"]
                    .as_str()
                    .unwrap_or_default();
                (
                    format!("{} {uri}", message["method"].as_str().unwrap()),
                    changes.unwrap_or_default(),
                )
            })
            .collect();
        client.shutdown();
        let texts = |uri: &str| -> Vec<&str> {
            let method = format!("textDocument/didChange {uri}");
            sent.iter()
                .filter(|(sent, _)| *sent == method)
                .map(|(_, text)| text.as_str())
                .collect()
        };
        // The whole-text server may be sent an earlier text too, should the test machine
        // pause between the edits: the last, in order, is what has to come before the
        // request.
        let whole = texts("file:///x/a.toml");
        assert!(
            whole.last() == Some(&"abc")
                && whole.windows(2).all(|pair| pair[0].len() < pair[1].len()),
            "{whole:?}"
        );
        assert_eq!(texts("file:///x/b.toml"), ["a", "b"]);
        assert_eq!(
            sent.last().map(|(method, _)| method.as_str()),
            Some("textDocument/completion ")
        );
    }

    fn publish(lsp: &gpui::Entity<Lsp>, id: ServerId, cx: &mut gpui::VisualTestContext) {
        let range = json!({"start": {"line": 0, "character": 0},
            "end": {"line": 0, "character": 0}});
        lsp.update(cx, |lsp, cx| {
            lsp.on_event(
                id,
                1,
                Event::Notification {
                    method: "textDocument/publishDiagnostics".into(),
                    params: json!({"uri": "file:///x/a.toml", "version": 0,
                        "diagnostics": [{"range": range, "message": "bad"}]}),
                },
                cx,
            );
        });
    }

    #[gpui::test]
    fn a_server_told_of_no_changes_should_still_show_its_problems(cx: &mut TestAppContext) {
        let (_dir, editor, lsp, cx) = toml_editor("nosync", cx);
        // Edited since it opened: the editor is past the version the server was told of.
        editor.update(cx, |editor, _| editor.lsp_version = 3);
        lsp.update(cx, |lsp, _| {
            lsp.servers.push(running_server(7, &editor, TextSync::Full));
            lsp.servers.push(running_server(8, &editor, TextSync::None));
        });
        publish(&lsp, 7, cx);
        let stale = editor.read_with(cx, |editor, _| editor.doc.diagnostics().len());
        publish(&lsp, 8, cx);
        let shown = editor.read_with(cx, |editor, _| editor.doc.diagnostics().len());
        assert_eq!((stale, shown), (0, 1));
    }

    #[gpui::test]
    fn restarting_a_running_server_should_clear_its_problems(cx: &mut TestAppContext) {
        let (_dir, editor, lsp, cx) = toml_editor("restart-clears", cx);
        lsp.update(cx, |lsp, _| {
            lsp.servers.push(running_server(7, &editor, TextSync::Full));
        });
        publish(&lsp, 7, cx);
        let before = editor.read_with(cx, |editor, _| editor.doc.diagnostics().len());
        lsp.update(cx, |lsp, cx| lsp.restart(None, cx));
        let after = editor.read_with(cx, |editor, _| editor.doc.diagnostics().len());
        assert_eq!((before, after), (1, 0));
    }
}
