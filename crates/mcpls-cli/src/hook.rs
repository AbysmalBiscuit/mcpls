//! Dispatching one agent hook invocation.
//!
//! A hook registration spawns `mcpls hook <event> --harness <name>`, writes
//! one JSON payload to its stdin, and reads one JSON payload back from its
//! stdout. The spelling is devkit's, so one manifest reads the same for both
//! tools. Claude Code, Codex, Grok and Antigravity send different payload shapes, so
//! `--harness` picks which dispatcher reads it.

mod antigravity;
mod codex;
mod grok;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use mcpls_core::backend::route;
use mcpls_core::bridge::{HookAgent, HookHost};
use mcpls_core::config::InstallCommand;
use mcpls_core::hooks::protocol::ServerStatus;
use mcpls_core::hooks::{
    ChangeEvent, ProbeOutcome, Request, Response, SocketIdentity, WatcherStatus, identity_for,
    probe, send, send_and_acknowledge,
};
use pabal::{
    AddContext, ClaudeCode, ClaudeCodeView, Fields, Payload, Response as HookOutput, Tool,
};
use serde::Deserialize;
use tokio::task::JoinSet;

/// How long a hook waits for an answer to `Changed` or `EndSession`, which
/// carry no context back and are never worth stalling an edit for.
const SOCKET_TIMEOUT: Duration = Duration::from_millis(50);

/// The client timeout tracks the owner's default operation deadline.
/// The acknowledgement has a separate allowance.
const FLUSH_SOCKET_TIMEOUT: Duration = Duration::from_millis(1500);

/// The agent harness that spawned a hook, which decides where its project
/// directory and session identity come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Harness {
    /// Claude Code, which names the project in `CLAUDE_PROJECT_DIR`.
    #[value(alias = "claude")]
    ClaudeCode,
    /// Codex, which names the project in every payload's `cwd`.
    Codex,
    /// Grok, which names the project in every payload's `cwd`.
    Grok,
    /// Antigravity, which names the project in each payload's `workspacePaths`.
    Antigravity,
}

/// The hook events mcpls answers, one verb per harness event.
///
/// The serde spelling is the harness's own `hook_event_name`, which a
/// manifest from before the verbs leaves as the only name the event has.
///
/// There is no `Stop`: context a `Stop` hook returns resumes the
/// conversation, so diagnostics wait for the next prompt instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::Subcommand, Deserialize)]
pub enum HookEvent {
    /// A tool call finished
    PostToolUse,
    /// A batch of parallel tool calls finished
    PostToolBatch,
    /// The user submitted a prompt
    UserPromptSubmit,
    /// The agent is about to call the model
    PreInvocation,
    /// The session ended
    SessionEnd,
}

impl HookEvent {
    /// The event a payload names in its `hook_event_name`, or `None` for a
    /// payload that is not JSON or an event mcpls does not answer.
    pub fn named_in(stdin: &str) -> Option<Self> {
        #[derive(Deserialize)]
        struct Named {
            hook_event_name: HookEvent,
        }
        serde_json::from_str::<Named>(stdin)
            .ok()
            .map(|named| named.hook_event_name)
    }

    /// The harness's `hook_event_name` for this event, which names the
    /// event of a payload that leaves it out.
    const fn wire_name(self) -> &'static str {
        match self {
            Self::PostToolUse => "PostToolUse",
            Self::PostToolBatch => "PostToolBatch",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::PreInvocation => "PreInvocation",
            Self::SessionEnd => "SessionEnd",
        }
    }
}

/// The directory a hook invocation names as its project, before
/// canonicalization, or `.` when it names none.
pub fn project_dir(harness: Harness, stdin: &str) -> PathBuf {
    let named = match harness {
        Harness::ClaudeCode => std::env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from),
        Harness::Codex => Payload::<pabal::Codex>::parse(stdin)
            .ok()
            .and_then(|payload| payload.cwd().map(Path::to_path_buf)),
        Harness::Grok => Payload::<pabal::Grok>::parse(stdin)
            .ok()
            .and_then(|payload| payload.cwd().map(Path::to_path_buf)),
        Harness::Antigravity => serde_json::from_str::<serde_json::Value>(stdin)
            .ok()
            .and_then(|payload| payload["workspacePaths"][0].as_str().map(PathBuf::from)),
    };
    named.unwrap_or_else(|| PathBuf::from("."))
}

/// Every file a tool call wrote, as the call names them.
///
/// pabal decides which tools write files. Each harness's hook file under
/// `plugin/hooks/` matches `PostToolUse` against the same tools, so a write
/// tool missing from a matcher goes unattributed.
fn written_paths(tool: Option<Tool<'_>>) -> Vec<PathBuf> {
    match tool {
        Some(Tool::Edit(edit)) => edit.paths(),
        _ => Vec::new(),
    }
}

/// The context a `Flush` response carries, when it carries a non-empty one.
fn flush_context(response: Option<Response>) -> Option<String> {
    match response {
        Some(Response::Flush {
            context: Some(text),
            ..
        }) if !text.is_empty() => Some(text),
        _ => None,
    }
}

/// The answer carrying a flush's context, or no answer when there is
/// nothing to report.
fn context_output(view: &impl AddContext, context: Option<String>) -> HookOutput {
    context.map_or_else(HookOutput::none, |text| view.add_context(&text))
}

/// One backend a hook talks to: the checkout it serves, the paths of the
/// tool call that fall in that checkout, and whether the hook flushes it.
struct Backend {
    identity: SocketIdentity,
    paths: Vec<PathBuf>,
    flush: bool,
}

/// Adds `incoming` to the group with its identity, or appends it as a new
/// group. Two identities are equal when they name the same socket.
fn merge_backend(backends: &mut Vec<Backend>, incoming: Backend) {
    match backends
        .iter_mut()
        .find(|backend| backend.identity.socket == incoming.identity.socket)
    {
        Some(existing) => {
            existing.paths.extend(incoming.paths);
            existing.flush |= incoming.flush;
        }
        None => backends.push(incoming),
    }
}

/// The backends a hook talks to, each with the paths it serves.
///
/// A file event goes to the backend of the file's checkout. The session's
/// backend comes first, then every linked checkout's backend, then any other
/// checkout that holds one of `paths`. A path in no checkout, or in `root`
/// itself, goes to the session's backend.
fn backends_for(root: &Path, session: &SocketIdentity, paths: Vec<PathBuf>) -> Vec<Backend> {
    let mut backends = vec![Backend {
        identity: session.clone(),
        paths: Vec::new(),
        flush: true,
    }];
    for checkout in route::linked_checkouts(root) {
        if let Ok(identity) = identity_for(&checkout) {
            merge_backend(
                &mut backends,
                Backend {
                    identity,
                    paths: Vec::new(),
                    flush: true,
                },
            );
        }
    }
    for path in paths {
        let identity = match route::route(root, &path) {
            Some((checkout, _)) => match identity_for(&checkout) {
                Ok(identity) => identity,
                Err(_) => continue,
            },
            None => session.clone(),
        };
        merge_backend(
            &mut backends,
            Backend {
                identity,
                paths: vec![path],
                flush: false,
            },
        );
    }
    backends
}

/// Convert returned errors to an empty answer; panics are not caught.
async fn silently<T: Default>(body: impl Future<Output = Result<T>>) -> T {
    body.await.unwrap_or_default()
}

/// Return hook JSON, or an empty answer on payload or socket failure.
pub async fn dispatch_payload(
    harness: Harness,
    event: HookEvent,
    stdin: &str,
    project_dir: &Path,
    identity: Option<&SocketIdentity>,
) -> String {
    let output = match harness {
        Harness::ClaudeCode => silently(run(event, stdin, project_dir, identity)).await,
        Harness::Codex => silently(codex::run(event, stdin, project_dir, identity)).await,
        Harness::Grok => silently(grok::run(event, stdin, project_dir, identity)).await,
        Harness::Antigravity => {
            return silently(antigravity::run(event, stdin, project_dir, identity)).await;
        }
    };
    output.to_string()
}

/// The payload's session and the agent it speaks for.
fn session_and_agent(payload: &impl Fields, host: HookHost) -> (String, HookAgent) {
    let session = payload.session_id().unwrap_or_default().to_owned();
    let agent = HookAgent {
        agent_id: payload.agent_id().map(str::to_owned),
        host,
    };
    (session, agent)
}

/// Whether a delivering hook reports a tool call's paths before it flushes, and how.
#[derive(Clone, Copy)]
enum Changes {
    None,
    Unattributed,
    Attributed,
}

/// Delivers one backend's share of a tool batch or prompt and returns the
/// context its `Flush` answer carries.
///
/// A backend the hook does not flush receives only the `Changed`, sent on its
/// own, so a checkout that holds no session gets the file event and nothing else.
async fn flush_backend(
    backend: Backend,
    agent: HookAgent,
    session: String,
    changes: Changes,
) -> Option<String> {
    let Backend {
        identity,
        paths,
        flush,
    } = backend;
    let report = match changes {
        Changes::None => None,
        Changes::Unattributed | Changes::Attributed => Some(Request::Changed {
            attributed: matches!(changes, Changes::Attributed),
            agent: agent.clone(),
            session: session.clone(),
            paths,
            event: ChangeEvent::Change,
        }),
    };
    if !flush {
        if let Some(report) = report {
            let _ = send(&identity, &report, SOCKET_TIMEOUT).await;
        }
        return None;
    }
    let requests: Vec<Request> = report
        .into_iter()
        .chain([Request::Flush { agent, session }])
        .collect();
    let responses = send_and_acknowledge(&identity, &requests, FLUSH_SOCKET_TIMEOUT)
        .await
        .ok()?;
    flush_context(responses.into_iter().last())
}

/// Delivers every backend's share at once, and joins the contexts they return
/// in backend order. Errors from one backend contribute nothing.
async fn flush_backends(
    backends: Vec<Backend>,
    agent: HookAgent,
    session: String,
    changes: Changes,
) -> Option<String> {
    let count = backends.len();
    let mut tasks = JoinSet::new();
    for (index, backend) in backends.into_iter().enumerate() {
        let agent = agent.clone();
        let session = session.clone();
        tasks.spawn(async move { (index, flush_backend(backend, agent, session, changes).await) });
    }
    let mut contexts = vec![None; count];
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, context)) = joined {
            contexts[index] = context;
        }
    }
    let texts: Vec<String> = contexts.into_iter().flatten().collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

/// Answers one Claude Code hook payload.
///
/// A file event goes to the backend of the file's checkout. The delivering
/// hooks read the session's backend and every linked checkout's backend.
async fn run(
    event: HookEvent,
    stdin: &str,
    project_dir: &Path,
    identity: Option<&SocketIdentity>,
) -> Result<HookOutput> {
    let payload = Payload::<ClaudeCode>::parse_named(event.wire_name(), stdin)?;
    let Some(identity) = identity else {
        return Ok(HookOutput::none());
    };
    let (session, agent) = session_and_agent(&payload, HookHost::Claude);

    match payload.view() {
        ClaudeCodeView::PostToolUse(post) => {
            let paths = written_paths(post.tool());
            if paths.is_empty() {
                return Ok(HookOutput::none());
            }
            for backend in backends_for(project_dir, identity, paths) {
                if backend.paths.is_empty() {
                    continue;
                }
                let changed = Request::Changed {
                    attributed: true,
                    agent: agent.clone(),
                    session: session.clone(),
                    paths: backend.paths,
                    event: ChangeEvent::Change,
                };
                if backend.identity.socket == identity.socket {
                    send(&backend.identity, &changed, SOCKET_TIMEOUT).await?;
                } else {
                    let _ = send(&backend.identity, &changed, SOCKET_TIMEOUT).await;
                }
            }
            Ok(HookOutput::none())
        }

        ClaudeCodeView::PostToolBatch(batch) => {
            let paths = batch
                .tool_calls()
                .flat_map(|call| written_paths(Some(call.tool)))
                .collect();
            let backends = backends_for(project_dir, identity, paths);
            let context = flush_backends(backends, agent, session, Changes::Unattributed).await;
            Ok(context_output(&batch, context))
        }

        ClaudeCodeView::UserPromptSubmit(prompt) => {
            let backends = backends_for(project_dir, identity, Vec::new());
            let context = flush_backends(backends, agent, session, Changes::None).await;
            Ok(context_output(&prompt, context))
        }

        ClaudeCodeView::SessionEnd(_) => {
            send(identity, &Request::EndSession { session }, SOCKET_TIMEOUT).await?;
            Ok(HookOutput::none())
        }

        _ => Ok(HookOutput::none()),
    }
}

/// The doctor's line for the backend's filesystem watcher.
///
/// The watcher lives in the backend now, so unlike the local scan this
/// replaces, the answer has to come back over the socket. `None` means
/// nothing answered, which the lines above this one have already explained.
fn watcher_line(watcher: Option<&WatcherStatus>) -> String {
    let Some(watcher) = watcher else {
        return "watcher: unknown; no backend answered".to_string();
    };
    match (&watcher.unwatched_reason, watcher.watching) {
        (Some(reason), _) => format!("watcher: not watching; {reason}"),
        // A count with a subtree missing from it reads exactly like a
        // count with nothing missing, so the reason travels with it.
        (None, true) => watcher.incomplete_reason.as_ref().map_or_else(
            || format!("watcher: {} directories watched", watcher.directories),
            |reason| {
                format!(
                    "watcher: {} directories watched; coverage is incomplete: {reason}",
                    watcher.directories
                )
            },
        ),
        (None, false) => "watcher: not watching; this backend predates the watcher".to_string(),
    }
}

/// How many candidate sockets or pipes the doctor probes when this
/// project's own socket answers nobody, so a runtime directory a stale
/// process left cluttered cannot turn one doctor run into an unbounded
/// wait for a human sitting at a terminal.
const MAX_FOREIGN_CANDIDATES: usize = 16;

/// A doctor run: the report a reader sees, and the faults it found.
///
/// `mcpls hook doctor` prints the text and exits 0, which the hook path
/// requires. `mcpls doctor` exits non-zero when `problems` is not empty.
pub struct Report {
    /// The report, one fact per line, without a trailing newline.
    pub text: String,
    /// Each fault, phrased for the line that ends the report.
    pub problems: Vec<String>,
}

impl Report {
    fn new(mut lines: Vec<String>, problems: Vec<String>) -> Self {
        lines.push(if problems.is_empty() {
            "problems: none".to_string()
        } else {
            format!("problems: {}", problems.join("; "))
        });
        Self {
            text: lines.join("\n"),
            problems,
        }
    }
}

/// Where the directory a doctor run examined was named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Examined {
    /// A path given on the command line.
    Argument,
    /// `CLAUDE_PROJECT_DIR`, which is what a real hook reads.
    ProjectDir,
    /// This process's working directory, nothing else having named one.
    WorkingDirectory,
}

impl Examined {
    /// How the report names where the directory came from.
    #[must_use]
    pub const fn origin(self) -> &'static str {
        match self {
            Self::Argument => "given on the command line",
            Self::ProjectDir => "from CLAUDE_PROJECT_DIR",
            Self::WorkingDirectory => "the working directory; CLAUDE_PROJECT_DIR is unset",
        }
    }
}

/// The directory a doctor run examines, before canonicalization, and where
/// its name came from.
///
/// Run by hand from a terminal inside an agent session, the doctor would
/// otherwise report on `CLAUDE_PROJECT_DIR` while the reader stands
/// somewhere else entirely, with nothing on the report saying so.
pub fn examined_directory(argument: Option<&Path>) -> (PathBuf, Examined) {
    if let Some(path) = argument {
        return (path.to_path_buf(), Examined::Argument);
    }
    std::env::var_os("CLAUDE_PROJECT_DIR").map_or_else(
        || (PathBuf::from("."), Examined::WorkingDirectory),
        |named| (PathBuf::from(named), Examined::ProjectDir),
    )
}

/// Probe this project's hook socket and describe what it finds: the
/// socket path, the directory hash each side computes, whether an owner
/// answers and how many hooks it has actually seen, which configured
/// language servers apply here and which of them are installed, and
/// whether `mcpls` resolves on `PATH`.
///
/// Socket failures are silent in hooks; this command reports their cause.
pub async fn doctor(
    project_dir: &Path,
    examined: Examined,
    root: &Path,
    identity: &SocketIdentity,
    local: Option<&mcpls_core::Resolved>,
) -> Report {
    doctor_scanning(
        project_dir,
        examined,
        root,
        identity,
        &Machine::detect(),
        local,
    )
    .await
}

/// The checkout root enclosing `project_dir`, or `project_dir` itself when
/// it cannot be resolved, so an unreachable directory still gets an answer.
pub fn checkout_root(project_dir: &Path) -> PathBuf {
    mcpls_core::hooks::project_root(project_dir).unwrap_or_else(|_| project_dir.to_path_buf())
}

/// What this project's own socket says about the backend behind it.
struct BackendAnswer {
    lines: Vec<String>,
    problems: Vec<String>,
    /// The watcher's state exists only where the backend runs, so only an
    /// owner's answer can carry it.
    watcher: Option<Box<WatcherStatus>>,
    servers: Vec<ServerStatus>,
}

async fn backend_answer(
    project_dir: &Path,
    identity: &SocketIdentity,
    prefix: &str,
    local: Option<&mcpls_core::Resolved>,
) -> BackendAnswer {
    let mut lines = Vec::new();
    let mut problems = Vec::new();
    let mut reported_watcher: Option<Box<WatcherStatus>> = None;
    let mut reported_servers: Vec<ServerStatus> = Vec::new();

    match probe(identity, &Request::Status, SOCKET_TIMEOUT).await {
        // Only the socket's owner can identify this project's service.
        ProbeOutcome::Answered(Response::Status {
            hash,
            pid,
            root,
            hooks_seen,
            version,
            uptime_ms,
            sessions,
            servers,
            config_fingerprint,
            watcher,
            owner: true,
            ..
        }) => {
            reported_watcher = Some(watcher);
            reported_servers = servers;
            lines.push(format!("server sees: {} -> {hash}", root.display()));
            lines.push(format!("backend pid: {pid}"));
            lines.push(hooks_seen_line(hooks_seen));
            lines.push(format!(
                "backend: mcpls {version}, up {}",
                uptime(uptime_ms)
            ));
            lines.push(sessions_line(&sessions));
            lines.push(config_line(
                &config_fingerprint,
                local.map(|local| local.config.fingerprint()).as_deref(),
            ));
        }
        // An owner deliberately explained itself; print that rather than
        // discarding it behind a timing guess.
        ProbeOutcome::Answered(Response::Error { message }) => {
            lines.push(format!(
                "server sees: an owner answered with an error: {message}"
            ));
            lines.push(BACKEND_PID_UNKNOWN.to_string());
            problems.push(format!("the backend answered with an error: {message}"));
        }
        // Some other, unexpected answer to a Status request. An owner
        // exists, evidenced by the answer itself, so this is not a
        // no-owner state either.
        ProbeOutcome::Answered(other) => {
            lines.push(format!(
                "server sees: an owner answered, but not with its own status: {other:?}"
            ));
            lines.push(BACKEND_PID_UNKNOWN.to_string());
        }
        // The socket accepted and the exchange failed: something holds it
        // that this build cannot talk to.
        ProbeOutcome::Unintelligible(error) => {
            lines.push(format!(
                "server sees: a socket is live but this build could not read its reply: \
                 {error}"
            ));
            lines.push(BACKEND_PID_UNKNOWN.to_string());
            problems.push("something holds the socket that this build cannot read".to_string());
        }
        ProbeOutcome::Refused(reply) => {
            lines.push(format!(
                "server sees: mcpls {} refused this build ({}): {}",
                reply.version,
                mcpls_core::backend::VERSION,
                refusal_text(reply.refusal.as_ref())
            ));
            lines.push(format!("backend pid: {}", reply.pid));
            problems.push(format!(
                "the backend refused this build: {}",
                refusal_text(reply.refusal.as_ref())
            ));
        }
        // A connection was accepted but nothing came back at all: there
        // is an owner, so naming some other directory as the reason
        // would be a guess. The foreign scan does not run here.
        ProbeOutcome::Busy => {
            lines.push(format!(
                "server sees: a socket answered nothing within {}ms; an owner may be busy",
                SOCKET_TIMEOUT.as_millis()
            ));
            lines.push(BACKEND_PID_UNKNOWN.to_string());
        }
        ProbeOutcome::NoOwner => {
            let foreign = find_foreign_owner(identity, project_dir, prefix).await;
            lines.push(no_owner_line(foreign));
            lines.push("backend pid: none".to_string());
        }
    }

    BackendAnswer {
        lines,
        problems,
        watcher: reported_watcher,
        servers: reported_servers,
    }
}

/// One line per linked checkout of `root`, naming the backend it routes to.
async fn worktree_backend_lines(root: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    for checkout in route::linked_checkouts(root) {
        let line = match identity_for(&checkout) {
            Ok(identity) => {
                let state = match probe(&identity, &Request::Status, SOCKET_TIMEOUT).await {
                    ProbeOutcome::Answered(_) | ProbeOutcome::Refused(_) => "running",
                    ProbeOutcome::NoOwner => "no backend",
                    ProbeOutcome::Busy => "busy",
                    ProbeOutcome::Unintelligible(_) => "unreadable",
                };
                format!(
                    "worktree backend: {} -> {} ({state})",
                    checkout.display(),
                    identity.hash
                )
            }
            Err(error) => format!(
                "worktree backend: {} -> no endpoint: {error}",
                checkout.display()
            ),
        };
        lines.push(line);
    }
    lines
}

/// `doctor`'s body, parameterized on the machine facts it reports.
///
/// Production reaches this through `doctor`, with the real ones. A test
/// supplies its own, since both are machine-wide: a scan filtered on the
/// real pipe prefix would enumerate an actual mcpls running on the
/// developer's own machine rather than only the pipe the test bound, and
/// an installed `mcpls` decides what the report says about `PATH`, which
/// otherwise passes an assertion locally and fails it on a bare runner.
async fn doctor_scanning(
    project_dir: &Path,
    examined: Examined,
    root: &Path,
    identity: &SocketIdentity,
    machine: &Machine,
    local: Option<&mcpls_core::Resolved>,
) -> Report {
    let mut lines = vec![
        format!("socket: {}", identity.socket.display()),
        format!(
            "hook sees: {} ({})",
            project_dir.display(),
            examined.origin()
        ),
        format!("root: {} -> {}", root.display(), identity.hash),
    ];
    lines.extend(worktree_backend_lines(root).await);
    let backend = backend_answer(project_dir, identity, &machine.pipe_prefix, local).await;
    lines.extend(backend.lines);
    let mut problems = backend.problems;

    if let Some(local) = local {
        lines.push(config_file_line(local));
        if let Some(ignored) = &local.ignored_project_config {
            lines.push(ignored_project_config_line(ignored));
        }
    }

    let requested = local
        .map(crate::config::servers_the_file_names)
        .unwrap_or_default();
    let servers = server_reports(
        &backend.servers,
        local.map(|local| &local.config),
        &requested,
        root,
    );
    lines.push(servers_line(&servers));
    problems.extend(servers.iter().filter_map(|server| server.problem.clone()));

    if machine.mcpls.is_none() {
        problems.push("mcpls is not on PATH, so no hook can reach a backend".to_string());
    }
    lines.push(on_path_line(machine.mcpls.as_deref()));
    lines.push(watcher_line(backend.watcher.as_deref()));

    Report::new(lines, problems)
}

/// A refusal as the doctor prints it.
pub fn refusal_text(refusal: Option<&mcpls_core::backend::Refusal>) -> String {
    use mcpls_core::backend::Refusal;
    match refusal {
        Some(Refusal::Build) => "the two builds differ".to_string(),
        Some(Refusal::HooksDisabled) => "its configuration turns hooks off".to_string(),
        Some(Refusal::InProcess) => "it serves one session in-process".to_string(),
        Some(other) => format!("{other:?}"),
        None => "no reason given".to_string(),
    }
}

/// What a doctor run reads off the machine rather than off its arguments.
struct Machine {
    /// The prefix the runtime-directory scan filters Windows pipe names by.
    pipe_prefix: String,
    /// Where `mcpls` resolves on `PATH`, or `None` when it resolves nowhere.
    mcpls: Option<PathBuf>,
}

impl Machine {
    fn detect() -> Self {
        Self {
            pipe_prefix: foreign_scan_prefix(),
            mcpls: mcpls_on_path(),
        }
    }
}

/// The prefix the production scan filters Windows pipe names by: the one
/// `windows_pipe_prefix` builds, which is the only place the naming scheme
/// exists, so the scan sees this user's own mcpls pipes and no other user's
/// and the two cannot drift apart. Unused on Unix, where the scan is
/// already confined to the directory `identity`'s own socket lives in.
#[cfg(windows)]
fn foreign_scan_prefix() -> String {
    mcpls_core::hooks::windows_pipe_prefix()
}

#[cfg(not(windows))]
const fn foreign_scan_prefix() -> String {
    String::new()
}

/// The `server sees` line for how many `Changed`, `Flush`, or `EndSession`
/// requests the answering owner has served since it started.
///
/// A count of zero does not, on its own, mean a plugin was never wired up:
/// a server that started moments ago, or just took over from a previous
/// owner, reads exactly the same as one nobody ever registered. The
/// doctor cannot tell those apart, so it states the count and hands the
/// reader the one thing that resolves the ambiguity, rather than guessing
/// at a cause.
fn hooks_seen_line(count: u64) -> String {
    if count == 0 {
        "hooks seen: none since this owner started; send a prompt or make an \
         edit in your Claude Code session for this project, then run the \
         doctor again; if it is still none after that, the plugin's hooks \
         are not reaching this server"
            .to_string()
    } else {
        format!("hooks seen: {count} request(s) since this owner started")
    }
}

fn uptime(ms: u64) -> String {
    let secs = ms / 1000;
    match (secs / 3600, secs / 60 % 60, secs % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m{s}s"),
        (h, m, _) => format!("{h}h{m}m"),
    }
}

fn sessions_line(sessions: &[String]) -> String {
    if sessions.is_empty() {
        "sessions: none attached".to_string()
    } else {
        format!(
            "sessions: {} attached ({})",
            sessions.len(),
            sessions.join(", ")
        )
    }
}

/// What the doctor says about one language server.
struct ServerReport {
    id: String,
    state: String,
    /// The fault this server contributes to the report's last line, for a
    /// server that would serve this checkout and cannot.
    problem: Option<String>,
}

/// What each configured language server is doing, or why it is doing
/// nothing.
///
/// Adds what the backend leaves out, and works with no backend running: a
/// server no project marker matches, and one whose binary is missing. Only
/// a server in `requested` counts a missing binary as a fault.
fn server_reports(
    reported: &[ServerStatus],
    config: Option<&mcpls_core::ServerConfig>,
    requested: &std::collections::BTreeSet<String>,
    root: &Path,
) -> Vec<ServerReport> {
    let mut reports: Vec<ServerReport> = reported
        .iter()
        .map(|server| ServerReport {
            id: server.id.clone(),
            state: server.state.to_string(),
            problem: None,
        })
        .collect();

    let Some(config) = config else {
        return reports;
    };
    let max_depth = Some(config.workspace.heuristics_max_depth);

    for server in &config.lsp_servers {
        let id = server.id().to_string();
        if reports.iter().any(|report| report.id == id) {
            continue;
        }
        if !server.should_spawn(root, max_depth) {
            reports.push(ServerReport {
                id,
                state: "not applicable here".to_string(),
                problem: None,
            });
        } else if resolve_program(&server.command, root).is_some() {
            reports.push(ServerReport {
                id,
                state: "installed".to_string(),
                problem: None,
            });
        } else {
            let problem = requested.contains(&id).then(|| {
                format!(
                    "your configuration asks for {id} and {} is not installed",
                    server.command
                )
            });
            let hint = server
                .install
                .as_ref()
                .and_then(InstallCommand::for_this_os)
                .map(|_| format!("; run `mcpls lsp install {id}`"))
                .unwrap_or_default();
            let state = format!("not installed: {} is not on PATH{hint}", server.command);
            reports.push(ServerReport { id, state, problem });
        }
    }

    reports
}

fn servers_line(servers: &[ServerReport]) -> String {
    if servers.is_empty() {
        "language servers: none".to_string()
    } else {
        let rendered: Vec<String> = servers
            .iter()
            .map(|server| format!("{} ({})", server.id, server.state))
            .collect();
        format!("language servers: {}", rendered.join(", "))
    }
}

/// The `config file:` line: the file this build resolved for the checkout
/// and the tier it won on, so a fingerprint that surprises a reader has
/// somewhere to lead.
fn config_file_line(local: &mcpls_core::Resolved) -> String {
    use mcpls_core::ConfigSource;
    let tier = match local.config.source {
        ConfigSource::Explicit => "named with --config or MCPLS_CONFIG",
        ConfigSource::Project => "this checkout's own, trusted",
        ConfigSource::Global => "the user's global config",
        ConfigSource::Defaults => "built-in defaults",
    };
    local.path.as_ref().map_or_else(
        || format!("config file: none ({tier})"),
        |path| format!("config file: {} ({tier})", path.display()),
    )
}

/// The line for an `mcpls.toml` discovery found at the checkout root and
/// skipped, which is the single most confusing state the configuration can
/// be in: the file a reader just edited has no effect and nothing else on
/// the report says why.
pub fn ignored_project_config_line(path: &Path) -> String {
    format!(
        "project config: {} was found and ignored; pass --trust-project-config \
         (or set MCPLS_TRUST_PROJECT_CONFIG=true) to load it",
        path.display()
    )
}

/// The `config:` line: the backend's fingerprint, and whether the one this
/// build loads for the checkout, the way a frontend would, agrees with it.
fn config_line(backend: &str, local: Option<&str>) -> String {
    match local {
        None => format!("config: {backend}"),
        Some(local) if local == backend => format!("config: {backend}, matches this build's"),
        Some(local) => format!(
            "config: {backend}, differs from this build's {local}; the backend's is in effect"
        ),
    }
}

/// What the runtime-directory scan found when this project's own socket
/// answered nobody.
enum ForeignOwners {
    /// The scan ran and no candidate identified itself as an owner.
    None {
        /// Whether the runtime location held more candidates than
        /// [`MAX_FOREIGN_CANDIDATES`] allowed this scan to examine. When
        /// true, "nothing is listening" covers only the candidates this
        /// scan actually reached.
        truncated: bool,
        /// How many candidates were live but unidentifiable: they
        /// accepted a connection and then either said nothing before the
        /// deadline or said something this build could not read. An mcpls
        /// speaking an older wire shape lands here, and reporting it as
        /// an absence is how the doctor would come to say nothing is
        /// running while something is.
        unidentified: usize,
    },
    /// An owner answered whose root is an ancestor or descendant of the
    /// project directory: the shape a server started one level up, or a
    /// `CLAUDE_PROJECT_DIR` pointing into a subdirectory, actually has.
    /// This is the one case the scan can name with evidence behind it.
    Related {
        root: PathBuf,
        pid: u32,
        /// How many further owners answered whose root also relates to
        /// the project directory. The name above is whichever of them the
        /// scan reached first in its sorted order, and a count here is
        /// what tells a reader it was one of several rather than the only
        /// candidate.
        others: usize,
        /// Whether the runtime location held more candidates than
        /// [`MAX_FOREIGN_CANDIDATES`] allowed this scan to examine. The
        /// named owner is evidence truncation cannot falsify, but the
        /// counts printed beside it are bounded by the cap exactly as
        /// every other variant's are.
        truncated: bool,
        /// How many candidates were live but unidentifiable, counted the
        /// same way as [`ForeignOwners::None::unidentified`]. Naming an
        /// owner does not end the scan, so this is the same total the
        /// other variants carry.
        unidentified: usize,
    },
    /// One or more owners answered, but none relate to this project's
    /// directory. Naming one of them would blame whichever happened to
    /// come first out of `read_dir`, an innocent project, for this
    /// project's own silence.
    Unrelated {
        /// How many unrelated owners answered among the candidates this
        /// scan actually examined.
        count: usize,
        /// Whether the runtime location held more candidates than
        /// [`MAX_FOREIGN_CANDIDATES`] allowed this scan to examine. When
        /// true, "none relate to this project" is not something the scan
        /// established for the candidates past its own limit.
        truncated: bool,
        /// How many candidates were live but unidentifiable, counted the
        /// same way as [`ForeignOwners::None::unidentified`]. One of them
        /// may well be this project's owner on an older wire shape.
        unidentified: usize,
    },
    /// The scan itself could not run, so nothing above is known one way
    /// or the other. Distinct from `None`, which is an answer the scan
    /// actually earned; this is the scan reporting that it never got to
    /// look.
    ScanFailed(String),
}

impl ForeignOwners {
    /// How many candidates were live but could not be identified.
    ///
    /// Every variant but `ScanFailed` carries a total over the candidates
    /// the scan set out to probe, because the scan runs to its limit
    /// whatever it finds along the way. `ScanFailed` never probed
    /// anything at all.
    const fn unidentified(&self) -> usize {
        match self {
            Self::None { unidentified, .. }
            | Self::Unrelated { unidentified, .. }
            | Self::Related { unidentified, .. } => *unidentified,
            Self::ScanFailed(_) => 0,
        }
    }

    /// Whether the runtime location held more candidates than the scan
    /// was allowed to examine.
    ///
    /// The cap bounds the scan itself rather than any one of its
    /// outcomes, so every variant the scan actually ran carries it.
    /// `ScanFailed` never got as far as listing the candidates.
    const fn truncated(&self) -> bool {
        match self {
            Self::None { truncated, .. }
            | Self::Unrelated { truncated, .. }
            | Self::Related { truncated, .. } => *truncated,
            Self::ScanFailed(_) => false,
        }
    }
}

/// The `server sees` line to print when nothing answers this project's own
/// socket.
///
/// Live but unidentifiable candidates get their own clause: they show
/// something runs, not whose. A capped scan says so last on every variant,
/// since its counts are floors.
fn no_owner_line(foreign: ForeignOwners) -> String {
    let unidentified = foreign.unidentified();
    let truncated = foreign.truncated();
    let line = match foreign {
        ForeignOwners::None {
            truncated: false, ..
        } => "server sees: no owner; nothing is listening on this project's socket".to_string(),
        ForeignOwners::None {
            truncated: true, ..
        } => format!(
            "server sees: no owner; checked {MAX_FOREIGN_CANDIDATES} other candidates and \
             none named an owner"
        ),
        ForeignOwners::Related {
            root, pid, others, ..
        } => {
            let named = format!(
                "server sees: no owner for this directory; an mcpls is running for {} \
                 (pid {pid}) instead",
                root.display()
            );
            match others {
                0 => named,
                1 => format!("{named}; 1 other mcpls instance also relates to this directory"),
                n => format!("{named}; {n} other mcpls instances also relate to this directory"),
            }
        }
        ForeignOwners::Unrelated { count: 1, .. } => {
            "server sees: no owner for this directory; 1 other mcpls instance is \
             running, none for this directory or a parent of it"
                .to_string()
        }
        ForeignOwners::Unrelated { count, .. } => format!(
            "server sees: no owner for this directory; {count} other mcpls instances are \
             running, none for this directory or a parent of it"
        ),
        ForeignOwners::ScanFailed(reason) => format!(
            "server sees: no owner for this directory; could not scan for other mcpls \
             instances: {reason}"
        ),
    };
    let line = match unidentified {
        0 => line,
        n => {
            let subject = if n == 1 {
                "other mcpls socket is"
            } else {
                "other mcpls sockets are"
            };
            format!(
                "{line}; {n} {subject} live but did not answer a status request this \
                 build could read"
            )
        }
    };
    if truncated {
        format!("{line}; more may exist beyond the scan's limit")
    } else {
        line
    }
}

/// Look for an mcpls answering another socket beside `identity`'s, so the
/// doctor can tell "nothing is running" from "one runs for a related
/// directory".
///
/// A socket is named by its root's hash, so an owner of a nested or parent
/// root is invisible to this project's own probe. Only such an owner is
/// named; any other root is a different project. Candidates are probed in
/// sorted order, so the cap cuts the same set each run.
async fn find_foreign_owner(
    identity: &SocketIdentity,
    project_dir: &Path,
    prefix: &str,
) -> ForeignOwners {
    let candidates = match foreign_candidates(identity, prefix) {
        Ok(candidates) => candidates,
        Err(error) => return ForeignOwners::ScanFailed(error.to_string()),
    };
    let truncated = candidates.len() > MAX_FOREIGN_CANDIDATES;
    let mut unrelated = 0usize;
    let mut unidentified = 0usize;
    // Scan past the first related owner, so the unidentified count is a
    // total in every variant; the candidate cap bounds the wait.
    let mut related = Option::<(PathBuf, u32)>::None;
    let mut related_count = 0usize;
    for socket in candidates.into_iter().take(MAX_FOREIGN_CANDIDATES) {
        let candidate = SocketIdentity {
            socket,
            lock: PathBuf::new(),
            hash: String::new(),
        };
        match probe(&candidate, &Request::Status, SOCKET_TIMEOUT).await {
            ProbeOutcome::Answered(Response::Status {
                pid,
                root,
                owner: true,
                ..
            }) => {
                if root.starts_with(project_dir) || project_dir.starts_with(&root) {
                    related_count += 1;
                    related.get_or_insert((root, pid));
                } else {
                    unrelated += 1;
                }
            }
            // Something holds the socket, likely an mcpls on an older wire
            // shape, so it is not an absence.
            ProbeOutcome::Refused(_) | ProbeOutcome::Busy | ProbeOutcome::Unintelligible(_) => {
                unidentified += 1;
            }
            // A socket file with nothing behind it, and an answer that
            // parsed but claimed no ownership. Neither is evidence that
            // anything is running here.
            ProbeOutcome::NoOwner | ProbeOutcome::Answered(_) => {}
        }
    }
    if let Some((root, pid)) = related {
        ForeignOwners::Related {
            root,
            pid,
            others: related_count - 1,
            truncated,
            unidentified,
        }
    } else if unrelated == 0 {
        ForeignOwners::None {
            truncated,
            unidentified,
        }
    } else {
        ForeignOwners::Unrelated {
            count: unrelated,
            truncated,
            unidentified,
        }
    }
}

/// The other sockets that might have an owner, alongside `identity`'s own
/// in the same runtime directory. `prefix` is unused: the directory
/// itself is already this scan's whole scope on Unix.
///
/// A missing runtime directory is not a failure: it means no mcpls has
/// ever run on this machine since it was last cleared, since the
/// directory is only created when an owner actually binds. Any other
/// error (permissions, most plausibly) is genuinely opaque and reported
/// as one.
#[cfg(not(windows))]
fn foreign_candidates(identity: &SocketIdentity, _prefix: &str) -> std::io::Result<Vec<PathBuf>> {
    let own = identity.socket.clone();
    let Some(dir) = identity.socket.parent() else {
        return Ok(Vec::new());
    };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut candidates: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| *path != own && path.extension().is_some_and(|ext| ext == "sock"))
        .collect();
    candidates.sort_unstable();
    Ok(candidates)
}

/// The other named pipes that might have an owner, read from the
/// system-wide pipe namespace and filtered to `prefix`, since Windows has
/// no per-project directory to list instead.
///
/// Unlike the Unix directory, this namespace always exists, so any
/// `read_dir` failure here is genuinely opaque rather than the clean
/// "nothing has ever run" answer a missing directory means on Unix.
#[cfg(windows)]
fn foreign_candidates(identity: &SocketIdentity, prefix: &str) -> std::io::Result<Vec<PathBuf>> {
    let mut candidates = std::collections::BTreeSet::new();
    for _ in 0..PIPE_LISTINGS {
        candidates.extend(
            std::fs::read_dir(r"\\.\pipe\")?
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| {
                    *path != identity.socket
                        && path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.starts_with(prefix))
                }),
        );
    }
    Ok(candidates.into_iter().collect())
}

/// One listing of the pipe namespace can silently omit a live pipe while
/// other processes create and close pipes, so the scan unions several.
#[cfg(windows)]
const PIPE_LISTINGS: usize = 3;

/// The doctor's answer when no socket identity can be derived: an
/// unreachable directory, or a socket path over the platform's limit.
///
/// Distinct from "server sees: no owner", where a socket exists and nothing
/// answers; here no socket can exist at all.
pub fn doctor_without_identity(
    project_dir: &Path,
    examined: Examined,
    error: &mcpls_core::Error,
) -> Report {
    let lines = vec![
        format!("socket: none; could not derive an identity for this directory: {error}"),
        format!(
            "hook sees: {} ({}) -> unknown",
            project_dir.display(),
            examined.origin()
        ),
        "server sees: nothing can run here; no socket exists to probe".to_string(),
        "backend pid: none".to_string(),
        on_path_line(mcpls_on_path().as_deref()),
        // Nothing can run here, so nothing can have answered about a
        // watcher either.
        watcher_line(None),
    ];
    Report::new(
        lines,
        vec![format!("no socket can exist for this directory: {error}")],
    )
}

/// What an owner prints for its pid when it exists but did not say which
/// process it is. Distinct from `none`, which the doctor prints only when
/// nothing holds the socket at all: the two send a reader to different
/// places, and one token for both sends half of them to the wrong one.
const BACKEND_PID_UNKNOWN: &str = "backend pid: unknown";

/// The `mcpls on PATH` line for `found`.
///
/// Split out of the doctor so both branches can be driven by a test.
fn on_path_line(found: Option<&Path>) -> String {
    found.map_or_else(
        || "mcpls on PATH: not found".to_string(),
        |path| format!("mcpls on PATH: {}; launch not checked", path.display()),
    )
}

/// The absolute path to an executable named `mcpls` (`mcpls.exe` on
/// Windows) on the first `PATH` entry that has one, or `None`.
///
/// Hooks run `mcpls` by name, so without it on `PATH` every hook silently
/// does nothing. A relative `PATH` entry is made absolute, since it means
/// nothing to the directory a hook later runs in.
fn mcpls_on_path() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) { "mcpls.exe" } else { "mcpls" };
    let path = std::env::var_os("PATH")?;
    resolve_on_path(&path, exe_name)
}

/// The absolute path to `exe_name` on the first entry of `path_var` (a
/// `PATH`-shaped value) that has an executable file by that name, or
/// `None`.
///
/// Split out of `mcpls_on_path` so a test can supply a `PATH` of its own
/// choosing rather than mutating this process's real environment, which a
/// multi-threaded test binary sharing one process cannot safely do.
fn resolve_on_path(path_var: &std::ffi::OsStr, exe_name: &str) -> Option<PathBuf> {
    std::env::split_paths(path_var)
        .map(|dir| dir.join(exe_name))
        .find(|candidate| is_executable_file(candidate))
        .map(|candidate| std::path::absolute(&candidate).unwrap_or(candidate))
}

/// The executable a configured language server `command` names for a
/// checkout at `root`, or `None` when nothing by that name is installed.
pub fn resolve_program(command: &str, root: &Path) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = searched_path(&path, on_wsl(), root);
    let extensions = std::env::var_os("PATHEXT");
    resolve_program_in(&path, extensions.as_deref(), command)
}

/// The `PATH` worth searching for a language server serving `root`.
///
/// On WSL a Windows binary cannot open the Linux paths a checkout outside
/// the Windows drives hands it, so those drives are dropped; stat'ing them
/// is also slow.
fn searched_path(path_var: &std::ffi::OsStr, wsl: bool, root: &Path) -> std::ffi::OsString {
    if !wsl || on_windows_drive(root) {
        return path_var.to_os_string();
    }
    std::env::join_paths(std::env::split_paths(path_var).filter(|dir| !on_windows_drive(dir)))
        .unwrap_or_else(|_| path_var.to_os_string())
}

/// Whether `path` lies on a Windows drive WSL mounts, `/mnt/<letter>`.
fn on_windows_drive(path: &Path) -> bool {
    use std::path::Component;
    let mut components = path.components();
    matches!(
        (components.next(), components.next(), components.next()),
        (Some(Component::RootDir), Some(Component::Normal(mnt)), Some(Component::Normal(drive)))
            if mnt == "mnt"
                && drive.len() == 1
                && drive.to_str().is_some_and(|d| d.chars().all(|c| c.is_ascii_alphabetic()))
    )
}

/// Whether this process runs under WSL, whose kernel names itself.
fn on_wsl() -> bool {
    static WSL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WSL.get_or_init(|| {
        std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|release| release.to_ascii_lowercase().contains("microsoft"))
    })
}

/// The executable `command` names: the file itself when the command spells
/// a path, otherwise the first `PATH` entry holding it.
///
/// Split out of `resolve_program` so a test can supply a `PATH` of its own
/// rather than mutating this process's real environment, which a
/// multi-threaded test binary sharing one process cannot safely do.
fn resolve_program_in(
    path_var: &std::ffi::OsStr,
    path_ext: Option<&std::ffi::OsStr>,
    command: &str,
) -> Option<PathBuf> {
    let named = Path::new(command);
    if named.components().count() > 1 {
        return is_executable_file(named)
            .then(|| std::path::absolute(named).unwrap_or_else(|_| named.to_path_buf()));
    }
    std::iter::once(command.to_string())
        .chain(
            executable_extensions(path_ext)
                .into_iter()
                .map(|extension| format!("{command}{extension}")),
        )
        .find_map(|name| resolve_on_path(path_var, &name))
}

/// The suffixes a bare command name may carry on this platform.
///
/// An npm-installed language server on Windows is a `.cmd` shim rather
/// than an `.exe`, and a configured `command` names neither, so a bare
/// name resolves against `PATHEXT` the way the shell itself would.
#[cfg(windows)]
fn executable_extensions(path_ext: Option<&std::ffi::OsStr>) -> Vec<String> {
    const FALLBACK: &str = ".COM;.EXE;.BAT;.CMD";
    path_ext
        .map_or_else(
            || FALLBACK.to_string(),
            |value| value.to_string_lossy().into_owned(),
        )
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(not(windows))]
const fn executable_extensions(_path_ext: Option<&std::ffi::OsStr>) -> Vec<String> {
    Vec::new()
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use mcpls_core::bridge::ServerLifecycle;
    use mcpls_core::config::HooksConfig;
    use serde_json::json;
    use strum::IntoEnumIterator;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    use super::*;

    /// Makes `dir` a checkout the way git itself would recognize one, so an
    /// enclosing directory cannot change the root a doctor test expects.
    fn mark_checkout(dir: &Path) {
        std::fs::create_dir(dir.join(".git")).expect("git dir");
        std::fs::write(dir.join(".git").join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    }

    /// The canned text a default `RecordingOwner` answers `Flush` with:
    /// multi-line, with a blank-free but indented second line, so a
    /// dispatcher that trims or re-wraps the owner's text before handing it
    /// to `additionalContext` fails the exact-value assertions below rather
    /// than passing on a fixture too flat to notice.
    const DEFAULT_FLUSH_TEXT: &str = "2 problems in a.rs\n  1 warning in b.rs\n";

    /// The hook JSON that hands `DEFAULT_FLUSH_TEXT` to the agent after `event`.
    fn flushed_context(event: HookEvent) -> String {
        json!({ "hookSpecificOutput": {
            "hookEventName": event.wire_name(), "additionalContext": DEFAULT_FLUSH_TEXT
        } })
        .to_string()
    }

    fn status(id: &str, state: ServerLifecycle) -> ServerStatus {
        ServerStatus {
            id: id.to_string(),
            state,
        }
    }

    /// Run the dispatcher over one payload, against the socket identity
    /// `project_dir` derives, and return what it printed.
    ///
    /// Nothing is listening on that identity unless the test bound one,
    /// which is the point of most of these: the silent-failure rule says an
    /// unreachable socket prints nothing and exits zero.
    async fn dispatch(payload: &serde_json::Value, project_dir: &Path) -> String {
        dispatch_raw(&payload.to_string(), project_dir).await
    }

    /// The same, from raw stdin bytes, so a payload that is not JSON at all
    /// goes through the same path.
    async fn dispatch_raw(stdin: &str, project_dir: &Path) -> String {
        let identity = mcpls_core::hooks::identity_for(project_dir).expect("identity");
        dispatch_named(Harness::ClaudeCode, stdin, project_dir, Some(&identity)).await
    }

    /// Dispatch the event the payload names, the way a bare `mcpls hook`
    /// does, answering nothing for an event mcpls does not handle.
    async fn dispatch_named(
        harness: Harness,
        stdin: &str,
        project_dir: &Path,
        identity: Option<&SocketIdentity>,
    ) -> String {
        match HookEvent::named_in(stdin) {
            Some(event) => {
                super::dispatch_payload(harness, event, stdin, project_dir, identity).await
            }
            None => String::new(),
        }
    }

    /// Run the dispatcher against a listener that records the requests it
    /// gets.
    async fn dispatch_against(payload: &serde_json::Value, recorder: &RecordingOwner) -> String {
        dispatch_as(Harness::ClaudeCode, payload, recorder).await
    }

    /// The same, for a hook spawned by `host`.
    async fn dispatch_as(
        host: Harness,
        payload: &serde_json::Value,
        recorder: &RecordingOwner,
    ) -> String {
        dispatch_named(
            host,
            &payload.to_string(),
            recorder.project_dir(),
            Some(&recorder.identity),
        )
        .await
    }

    /// A `SocketIdentity` whose socket and lock live inside `dir`, built
    /// field by field rather than through `identity_for`, which would put
    /// the socket in the real runtime directory. `hash` and `lock` are
    /// never used by a `RecordingOwner`, which owns its socket directly
    /// rather than through `HookListener`'s lock file.
    fn temp_identity(dir: &Path) -> SocketIdentity {
        let suffix = format!("owner-{}", rand_suffix());
        #[cfg(windows)]
        let socket = PathBuf::from(format!(r"\\.\pipe\mcpls-recording-{suffix}"));
        #[cfg(not(windows))]
        let socket = dir.join(format!("{suffix}.sock"));
        SocketIdentity {
            lock: dir.join(format!("{suffix}.lock")),
            socket,
            hash: suffix,
        }
    }

    /// A per-call suffix, so two tests running in parallel never collide on
    /// a Windows pipe name, which is process-global rather than
    /// directory-scoped.
    fn rand_suffix() -> u64 {
        use std::hash::{Hash, Hasher};
        use std::sync::atomic::{AtomicU64, Ordering};

        // The pid separates concurrent processes, the counter separates
        // calls within one. The clock cannot: it ticks every 100ns and
        // `DefaultHasher` is unseeded, so simultaneous starts collide.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::process::id().hash(&mut hasher);
        COUNTER.fetch_add(1, Ordering::Relaxed).hash(&mut hasher);
        hasher.finish()
    }

    /// The op name for a `Request`, e.g. "changed" or "flush", matching the
    /// wire's own `op` tag.
    fn op_name(request: &Request) -> String {
        match request {
            Request::Changed { .. } => "changed",
            Request::Flush { .. } => "flush",
            Request::Ack { .. } => "ack",
            Request::EndSession { .. } => "end_session",
            Request::Status => "status",
            Request::Lsp { .. } => "lsp",
        }
        .to_string()
    }

    /// How `RecordingOwner` answers requests. Each flag is an independent
    /// switch a test sets for its scenario, so they are not an enum.
    #[derive(Clone)]
    #[allow(clippy::struct_excessive_bools)]
    struct OwnerBehavior {
        flush_text: Option<String>,
        flush_delay: Duration,
        changed_errors: bool,
        /// What `Status` reports as its directory hash, startup root, and
        /// hook-request count. Empty/zero by default, which is fine for
        /// every test that never sends `Status` against this behavior.
        status_hash: String,
        status_root: PathBuf,
        status_hooks_seen: u64,
        /// What `Status` reports its filesystem watcher is doing. Not
        /// watching by default, which is what a backend that predates the
        /// field reports too.
        status_watcher: WatcherStatus,
        /// Whether `Status` answers as the socket's owner. `true` by
        /// default, since only an owner ever answers in every other test;
        /// one test sets this to `false` to prove the foreign-owner scan
        /// ignores an answer that says it is not the owner, the way a
        /// future forwarding proxy would.
        status_owner: bool,
        /// Whether a connection is accepted and then held open without
        /// ever being read or answered, standing in for a real owner that
        /// is busy past the client's deadline. `false` by default; one
        /// test sets it to prove the doctor tells this apart from nobody
        /// being there at all.
        silent: bool,
        /// When set, `Status` answers with `Response::Error { message }`
        /// instead of its usual `Response::Status`, the shape an owner
        /// uses to explain a request it could not satisfy. `None` by
        /// default.
        status_error: Option<String>,
        /// When set, `Status` answers with this exact JSON line instead
        /// of going through `Response`'s own serialization at all,
        /// standing in for a wire shape this build's `Response` cannot
        /// represent (a previous version missing a field this build now
        /// requires). `None` by default.
        status_raw_line: Option<String>,
        handshake_reply_raw: Option<String>,
        /// Whether the connection is closed right after a `Flush` is
        /// answered, before any acknowledgement can be read. `false` by
        /// default; one test sets it to prove a report already in hand is
        /// printed regardless of what the acknowledgement meets.
        hang_up_after_flush: bool,
    }

    impl Default for OwnerBehavior {
        fn default() -> Self {
            Self {
                flush_text: None,
                flush_delay: Duration::ZERO,
                changed_errors: false,
                status_hash: String::new(),
                status_root: PathBuf::new(),
                status_hooks_seen: 0,
                status_watcher: WatcherStatus::default(),
                status_owner: true,
                silent: false,
                status_error: None,
                status_raw_line: None,
                handshake_reply_raw: None,
                hang_up_after_flush: false,
            }
        }
    }

    /// A plausible answer to `request` under `behavior`.
    ///
    /// A real owner answers `Changed` with `Response::Error` once its
    /// sweeper has stopped (ordinarily: shutdown) rather than silently
    /// dropping the path, which `behavior.changed_errors` reproduces here.
    fn answer(request: &Request, behavior: &OwnerBehavior) -> Response {
        match request {
            Request::Changed { paths, .. } => {
                if behavior.changed_errors {
                    Response::Error {
                        message: "mcpls is shutting down; these paths were not queued".to_string(),
                    }
                } else {
                    Response::Changed {
                        queued: paths.len(),
                    }
                }
            }
            Request::Flush { .. } => Response::Flush {
                context: behavior.flush_text.clone(),
                token: behavior.flush_text.as_ref().map(|_| 1),
            },
            Request::Ack { .. } => Response::Ack,
            Request::EndSession { .. } => Response::EndSession,
            Request::Status => behavior.status_error.as_ref().map_or_else(
                || Response::Status {
                    hash: behavior.status_hash.clone(),
                    socket: PathBuf::new(),
                    pid: std::process::id(),
                    owner: behavior.status_owner,
                    root: behavior.status_root.clone(),
                    hooks_seen: behavior.status_hooks_seen,
                    version: "0.3.9".to_string(),
                    uptime_ms: 61_000,
                    sessions: vec!["s1".to_string(), "connection-4".to_string()],
                    servers: vec![status("rust", ServerLifecycle::Running)],
                    config_fingerprint: "00000000000000ff".to_string(),
                    watcher: Box::new(behavior.status_watcher.clone()),
                },
                |message| Response::Error {
                    message: message.clone(),
                },
            ),
            Request::Lsp { .. } => Response::Lsp {
                servers: Vec::new(),
            },
        }
    }

    /// A listener on a temporary socket that records every request it is
    /// sent, in order, and answers each plausibly.
    ///
    /// It speaks the wire format itself rather than wrapping `HookListener`,
    /// whose handler cannot see connection boundaries, so it can count
    /// connections.
    struct RecordingOwner {
        dir: tempfile::TempDir,
        identity: SocketIdentity,
        requests: Arc<Mutex<Vec<Request>>>,
        connections: Arc<AtomicUsize>,
        _cancel: tokio::sync::watch::Sender<bool>,
    }

    impl RecordingOwner {
        /// Bind and start serving, answering every `Flush` with
        /// [`DEFAULT_FLUSH_TEXT`] immediately and every `Changed` with
        /// `Response::Changed`.
        fn start() -> Self {
            Self::start_with_flush(Some(DEFAULT_FLUSH_TEXT.to_string()))
        }

        /// The same, answering every `Flush` with `flush_text` instead.
        fn start_with_flush(flush_text: Option<String>) -> Self {
            Self::start_with(OwnerBehavior {
                flush_text,
                ..OwnerBehavior::default()
            })
        }

        /// The same, waiting `delay` before answering each `Flush`. Used to
        /// prove a client actually waits out an owner slower than an
        /// instant in-process reply, rather than merely using whichever
        /// timeout constant happens to be in scope at its call site.
        fn start_with_flush_delay(flush_text: Option<String>, delay: Duration) -> Self {
            Self::start_with(OwnerBehavior {
                flush_text,
                flush_delay: delay,
                ..OwnerBehavior::default()
            })
        }

        /// The same, answering every `Changed` with `Response::Error`
        /// instead of `Response::Changed`, the shape a real owner sends
        /// once its sweeper has stopped taking new paths (ordinarily:
        /// shutdown). `Flush` still answers `flush_text` normally, so a
        /// `PostToolBatch`'s `changed` erroring must not be allowed to
        /// swallow its own `flush`'s context.
        fn start_with_changed_error(flush_text: Option<String>) -> Self {
            Self::start_with(OwnerBehavior {
                flush_text,
                changed_errors: true,
                ..OwnerBehavior::default()
            })
        }

        /// The same, closing the connection the moment a `Flush` has been
        /// answered.
        fn start_hanging_up_after_flush(flush_text: Option<String>) -> Self {
            Self::start_with(OwnerBehavior {
                flush_text,
                hang_up_after_flush: true,
                ..OwnerBehavior::default()
            })
        }

        /// Not `async`: everything here is a synchronous bind or a plain
        /// `tokio::spawn` call, which needs a runtime running (true of
        /// every `#[tokio::test]` caller) but not an `async` caller.
        fn start_with(behavior: OwnerBehavior) -> Self {
            let dir = tempfile::tempdir().expect("a temp dir");
            let identity = temp_identity(dir.path());
            Self::start_on(dir, identity, behavior)
        }

        /// The same, bound on `identity` rather than one generated fresh.
        ///
        /// Lets a caller start an owner on the exact socket some other,
        /// independently derived identity names, which `mcpls hook
        /// doctor`'s tests need: the socket the doctor connects to has to
        /// be the one it computed for a project directory, not one this
        /// harness invented.
        fn start_on(
            dir: tempfile::TempDir,
            identity: SocketIdentity,
            behavior: OwnerBehavior,
        ) -> Self {
            let requests: Arc<Mutex<Vec<Request>>> = Arc::new(Mutex::new(Vec::new()));
            let connections = Arc::new(AtomicUsize::new(0));
            let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);

            // Bound before returning: the spawned task may not run before
            // the caller's first `send`, which a missing socket refuses.
            let listener = bind_owner(&identity.socket);
            tokio::spawn(accept_loop(
                listener,
                identity.socket.clone(),
                Arc::clone(&requests),
                Arc::clone(&connections),
                behavior,
                cancel_rx,
            ));

            Self {
                dir,
                identity,
                requests,
                connections,
                _cancel: cancel_tx,
            }
        }

        /// An owner bound on `identity` whose `Status` claims `root` as its
        /// startup directory and `hooks_seen` requests answered.
        ///
        /// Uses `identity_hash`, since `identity_for` fails on a host whose
        /// runtime directory makes the socket path too long.
        fn start_reporting_status(identity: SocketIdentity, root: &Path, hooks_seen: u64) -> Self {
            let hash = mcpls_core::hooks::identity_hash(root)
                .expect("identity hash for the reported root");
            let dir = tempfile::tempdir().expect("a temp dir");
            Self::start_on(
                dir,
                identity,
                OwnerBehavior {
                    status_hash: hash,
                    status_root: root.to_path_buf(),
                    status_hooks_seen: hooks_seen,
                    // A watching backend, so the watcher line is checked
                    // against a reported state, not the empty default.
                    status_watcher: WatcherStatus {
                        watching: true,
                        directories: 7,
                        unwatched_reason: None,
                        incomplete_reason: None,
                    },
                    ..OwnerBehavior::default()
                },
            )
        }

        /// An owner bound on `identity`, answering `Status` with `owner:
        /// false`, the shape a forwarding proxy would answer with rather
        /// than an actual owner.
        fn start_reporting_non_owner(identity: SocketIdentity, root: &Path) -> Self {
            let hash = mcpls_core::hooks::identity_hash(root)
                .expect("identity hash for the reported root");
            let dir = tempfile::tempdir().expect("a temp dir");
            Self::start_on(
                dir,
                identity,
                OwnerBehavior {
                    status_hash: hash,
                    status_root: root.to_path_buf(),
                    status_owner: false,
                    ..OwnerBehavior::default()
                },
            )
        }

        /// An owner bound on `identity` that accepts a connection and then
        /// never reads or answers it, standing in for a real owner too
        /// busy to get back to the client within its deadline.
        fn start_silent(identity: SocketIdentity) -> Self {
            let dir = tempfile::tempdir().expect("a temp dir");
            Self::start_on(
                dir,
                identity,
                OwnerBehavior {
                    silent: true,
                    ..OwnerBehavior::default()
                },
            )
        }

        /// An owner bound on `identity` that answers `Status` with a
        /// well-formed `Response::Error` instead of its usual
        /// `Response::Status`, the shape an owner uses to explain a
        /// request it deliberately could not satisfy.
        fn start_answering_status_with_error(identity: SocketIdentity, message: &str) -> Self {
            let dir = tempfile::tempdir().expect("a temp dir");
            Self::start_on(
                dir,
                identity,
                OwnerBehavior {
                    status_error: Some(message.to_string()),
                    ..OwnerBehavior::default()
                },
            )
        }

        /// An owner bound on `identity` that answers `Status` with a raw
        /// JSON line this build's own `Response` cannot represent,
        /// standing in for a previous version's wire shape missing a
        /// field this build now requires.
        fn start_answering_status_with_raw_line(identity: SocketIdentity, raw_line: &str) -> Self {
            let dir = tempfile::tempdir().expect("a temp dir");
            Self::start_on(
                dir,
                identity,
                OwnerBehavior {
                    status_raw_line: Some(raw_line.to_string()),
                    ..OwnerBehavior::default()
                },
            )
        }

        fn start_answering_handshake_with_raw_line(
            identity: SocketIdentity,
            raw_line: &str,
        ) -> Self {
            let dir = tempfile::tempdir().expect("a temp dir");
            Self::start_on(
                dir,
                identity,
                OwnerBehavior {
                    handshake_reply_raw: Some(raw_line.to_string()),
                    ..OwnerBehavior::default()
                },
            )
        }

        /// The directory the dispatcher treats as `CLAUDE_PROJECT_DIR`.
        fn project_dir(&self) -> &Path {
            self.dir.path()
        }

        /// The requests received, in order, in full.
        fn requests(&self) -> Vec<Request> {
            self.requests.lock().expect("requests lock").clone()
        }

        /// The op names received, in order: "changed", "flush", and so on.
        fn ops(&self) -> Vec<String> {
            self.requests().iter().map(op_name).collect()
        }

        /// How many client connections the socket has accepted.
        fn connections(&self) -> usize {
            self.connections.load(Ordering::SeqCst)
        }
    }

    /// Read newline-delimited requests off `stream` until it closes,
    /// recording each and answering it before reading the next. Generic
    /// over the stream type so the same loop body serves both a Unix
    /// socket and a Windows named pipe.
    async fn serve_connection<S>(
        mut stream: S,
        requests: Arc<Mutex<Vec<Request>>>,
        behavior: OwnerBehavior,
    ) where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        use mcpls_core::backend::{Handshake, HandshakeReply};
        use tokio::io::AsyncReadExt as _;

        if behavior.silent {
            // An owner that accepts and never answers; `stream` stays open
            // while the test's runtime lives.
            std::future::pending::<()>().await;
        }

        let mut line = Vec::new();
        loop {
            let Ok(byte) = stream.read_u8().await else {
                return;
            };
            if byte == b'\n' {
                break;
            }
            line.push(byte);
        }
        if serde_json::from_slice::<Handshake>(&line).is_err() {
            return;
        }
        let raw_reply = behavior.handshake_reply_raw.is_some();
        let mut reply = if let Some(raw) = &behavior.handshake_reply_raw {
            raw.as_bytes().to_vec()
        } else {
            let Ok(reply) = serde_json::to_vec(&HandshakeReply::new(0, None)) else {
                return;
            };
            reply
        };
        reply.push(b'\n');
        if stream.write_all(&reply).await.is_err() || raw_reply {
            return;
        }

        let (reader, mut writer) = tokio::io::split(stream);
        let mut lines = tokio::io::BufReader::new(reader).lines();

        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(request) = serde_json::from_str::<Request>(&line) else {
                return;
            };
            if matches!(request, Request::Flush { .. }) && !behavior.flush_delay.is_zero() {
                tokio::time::sleep(behavior.flush_delay).await;
            }

            let hang_up = behavior.hang_up_after_flush && matches!(request, Request::Flush { .. });

            // A raw line stands in for an older wire shape this build's
            // `Response` cannot represent.
            let mut out = if matches!(request, Request::Status)
                && let Some(raw) = &behavior.status_raw_line
            {
                raw.clone()
            } else {
                let response = answer(&request, &behavior);
                let Ok(serialized) = serde_json::to_string(&response) else {
                    return;
                };
                serialized
            };
            requests.lock().expect("requests lock").push(request);

            out.push('\n');
            if writer.write_all(out.as_bytes()).await.is_err() {
                return;
            }
            if writer.flush().await.is_err() {
                return;
            }
            if hang_up {
                return;
            }
        }
    }

    /// Bind the owner's socket synchronously.
    #[cfg(not(windows))]
    fn bind_owner(socket: &Path) -> tokio::net::UnixListener {
        if let Some(parent) = socket.parent() {
            std::fs::create_dir_all(parent).expect("the socket's directory");
        }
        tokio::net::UnixListener::bind(socket).expect("bind the recording owner")
    }

    /// Accept every client on `listener`, counting each one and serving it.
    /// `_socket` is unused here: a `UnixListener` never needs to recreate
    /// itself between clients the way a named pipe does, but the parameter
    /// is kept so both platforms share one call site in
    /// `RecordingOwner::start_with`.
    #[cfg(not(windows))]
    async fn accept_loop(
        listener: tokio::net::UnixListener,
        _socket: PathBuf,
        requests: Arc<Mutex<Vec<Request>>>,
        connections: Arc<AtomicUsize>,
        behavior: OwnerBehavior,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) {
        loop {
            tokio::select! {
                result = cancel.changed() => {
                    if result.is_err() || *cancel.borrow() {
                        return;
                    }
                }
                accepted = listener.accept() => {
                    let Ok((stream, _addr)) = accepted else {
                        return;
                    };
                    connections.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(serve_connection(
                        stream,
                        Arc::clone(&requests),
                        behavior.clone(),
                    ));
                }
            }
        }
    }

    /// Create the owner's first pipe instance synchronously.
    #[cfg(windows)]
    fn bind_owner(socket: &Path) -> tokio::net::windows::named_pipe::NamedPipeServer {
        tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(socket)
            .expect("create the recording owner pipe")
    }

    /// Accept every client on `server`'s pipe, counting each one and
    /// serving it. `socket` is the pipe path `server` was created on, kept
    /// alongside it so each accepted client's replacement instance can be
    /// created on the same name.
    #[cfg(windows)]
    async fn accept_loop(
        mut server: tokio::net::windows::named_pipe::NamedPipeServer,
        socket: PathBuf,
        requests: Arc<Mutex<Vec<Request>>>,
        connections: Arc<AtomicUsize>,
        behavior: OwnerBehavior,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) {
        use tokio::net::windows::named_pipe::ServerOptions;
        loop {
            tokio::select! {
                result = cancel.changed() => {
                    if result.is_err() || *cancel.borrow() {
                        return;
                    }
                }
                connected = server.connect() => {
                    if connected.is_err() {
                        return;
                    }
                    // Keep an instance available during handoff to avoid FILE_NOT_FOUND.
                    let Ok(next) = ServerOptions::new().create(&socket) else {
                        return;
                    };
                    let current = std::mem::replace(&mut server, next);
                    connections.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(serve_connection(
                        current,
                        Arc::clone(&requests),
                        behavior.clone(),
                    ));
                }
            }
        }
    }

    #[tokio::test]
    async fn test_patch_envelopes_control_writer_claims() {
        for (patch, expected) in [
            ("*** Update File: outside.rs", vec![]),
            (
                "*** Begin Patch\r\n*** Add File: new name.rs\r\n+*** Delete File: content.rs\r\n*** Update File: old.rs\r\n*** Move to: moved.rs\r\n@@\r\n-old\r\n+new\r\n*** Delete File: gone.rs\r\n*** End Patch\r\n",
                vec!["new name.rs", "old.rs", "moved.rs", "gone.rs"],
            ),
            (
                "*** Begin Patch\n*** Move to: orphan.rs\n*** End Patch",
                vec![],
            ),
            ("*** Begin Patch\n*** Delete File: lost.rs", vec![]),
        ] {
            let recorder = RecordingOwner::start();
            let cwd = recorder.project_dir().join("subdir");
            dispatch_as(
                Harness::Codex,
                &json!({
                    "hook_event_name": "PostToolUse", "session_id": "root",
                    "agent_id": "child", "cwd": cwd, "tool_name": "apply_patch",
                    "tool_input": {"command": patch}
                }),
                &recorder,
            )
            .await;
            let requests = recorder.requests();
            let Request::Changed { paths, .. } = &requests[0] else {
                panic!("changed");
            };
            assert_eq!(
                *paths,
                expected
                    .iter()
                    .map(|path| cwd.join(path))
                    .collect::<Vec<_>>(),
                "{patch}"
            );
            let wire = serde_json::to_value(&requests[0]).unwrap();
            assert_eq!(wire["attributed"], true);
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn real_dispatchers_deliver_only_each_agents_written_file() {
        use mcpls_core::bridge::{
            DiagnosticsDelivery, FloorTable, NotificationCache, ResourceSubscriptions,
            ServerSettle, Translator,
        };
        use mcpls_core::config::{DiagnosticsConfig, ServerId};
        use mcpls_core::hooks::service::{HookLocation, HookStats, StatusExtras, build_handler};
        use mcpls_core::hooks::sweep::Sweeper;
        use mcpls_core::hooks::{HookListener, PathFilter};
        use mcpls_core::mcp::McplsServer;
        for host in [Harness::ClaudeCode, Harness::Codex] {
            let dir = tempfile::tempdir().unwrap();
            let root = dunce::canonicalize(dir.path()).unwrap();
            let identity = temp_identity(&root);
            let cache = Arc::new(tokio::sync::Mutex::new(NotificationCache::new()));
            let delivery = Arc::new(tokio::sync::Mutex::new(DiagnosticsDelivery::new(
                DiagnosticsConfig::default(),
            )));
            delivery
                .lock()
                .await
                .set_baseline(std::collections::HashMap::new());
            let translator = Arc::new(Translator::new());
            let roots: Arc<[PathBuf]> = Arc::from(vec![root.clone()]);
            let server = Arc::new(McplsServer::new(
                Arc::clone(&translator),
                Arc::clone(&cache),
                Arc::clone(&roots),
                Arc::new(ResourceSubscriptions::new()),
                false,
                delivery,
                Arc::new(FloorTable::new(&DiagnosticsConfig::default(), &[])),
                DiagnosticsConfig::default(),
                Arc::new(ServerSettle::new(
                    Duration::from_millis(1),
                    Duration::from_secs(1),
                )),
            ));
            let sweeper = Arc::new(Sweeper::new(
                translator,
                PathFilter::new(
                    roots,
                    Arc::new(std::collections::HashMap::from([(
                        "rs".into(),
                        "rust".into(),
                    )])),
                    None,
                ),
                Duration::from_millis(500),
                100,
            ));
            let (cancel, rx) = tokio::sync::watch::channel(false);
            let listener = HookListener::acquire(&identity).await.unwrap().unwrap();
            let listener_task = tokio::spawn(listener.serve(
                build_handler(
                    server,
                    sweeper,
                    HookLocation {
                        identity: identity.clone(),
                        root: root.clone(),
                    },
                    Arc::new(HookStats::default()),
                    Arc::new(StatusExtras::default),
                    rx.clone(),
                ),
                Duration::from_secs(1),
                rx,
            ));
            for agent in ["a", "b"] {
                let path = root.join(format!("{agent}.rs"));
                std::fs::write(&path, "broken").unwrap();
                let payload = json!({
                    "hook_event_name": "PostToolUse",
                    "session_id": "root", "agent_id": agent, "cwd": root,
                    "tool_name": if matches!(host, Harness::Codex) { "apply_patch" } else { "Edit" }, "tool_input": {"file_path": path, "command": format!("*** Begin Patch\n*** Update File: {agent}.rs\n@@\n-old\n+new\n*** End Patch\n")},
                    "tool_calls": [{"tool_name": "Edit", "tool_input": {"file_path": path}}]
                });
                dispatch_named(host, &payload.to_string(), &root, Some(&identity)).await;
            }
            for name in ["a", "b", "unowned"] {
                let uri =
                    mcpls_core::bridge::path_to_uri(&root.join(format!("{name}.rs"))).unwrap();
                let diagnostic = serde_json::from_value(json!({
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                    "severity": 1, "message": format!("{name} error")
                })).unwrap();
                cache.lock().await.store_diagnostics(
                    &ServerId::from("rust"),
                    &uri,
                    None,
                    vec![diagnostic],
                );
            }
            for (agent, expected) in [(Some("a"), "a"), (Some("b"), "b"), (None, "unowned")] {
                let payload = json!({"hook_event_name": "UserPromptSubmit", "session_id": "root", "agent_id": agent, "cwd": root});
                let output =
                    dispatch_named(host, &payload.to_string(), &root, Some(&identity)).await;
                assert!(output.contains(&format!("{expected} error")), "{output}");
                for other in ["a", "b", "unowned"] {
                    if other != expected {
                        assert!(!output.contains(&format!("{other} error")), "{output}");
                    }
                }
                let repeated =
                    dispatch_named(host, &payload.to_string(), &root, Some(&identity)).await;
                assert!(!repeated.contains(" error"), "{repeated}");
            }
            cancel.send(true).unwrap();
            listener_task.await.unwrap();
        }
    }

    #[test]
    fn test_the_flush_timeout_tracks_the_op_deadline_default() {
        assert_eq!(
            FLUSH_SOCKET_TIMEOUT,
            Duration::from_millis(HooksConfig::default().op_deadline_ms),
            "a client timeout tighter than the server's own op_deadline_ms \
             default is never right; if the spec's default changes, this \
             constant must change deliberately alongside it"
        );
    }

    /// Well past the old, uniform 50ms bound and well inside
    /// `FLUSH_SOCKET_TIMEOUT`'s 1500ms: a ~15x margin under the timeout
    /// budget and a 2x margin over the bound a flush-bearing op must no
    /// longer be held to, so this is not a flake risk the way a
    /// tight-margin timing test would be.
    const SLOW_FLUSH_DELAY: Duration = Duration::from_millis(100);

    #[tokio::test]
    async fn test_a_missing_identity_produces_no_output_for_socket_using_arms() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let out = dispatch_named(
            Harness::ClaudeCode,
            &json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1" }).to_string(),
            dir.path(),
            None,
        )
        .await;
        assert_eq!(out, "");
    }

    #[tokio::test]
    async fn test_user_prompt_submit_waits_out_a_slow_owner_within_the_flush_timeout() {
        let recorder = RecordingOwner::start_with_flush_delay(
            Some(DEFAULT_FLUSH_TEXT.to_string()),
            SLOW_FLUSH_DELAY,
        );
        let out = dispatch_against(
            &json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1" }),
            &recorder,
        )
        .await;

        assert_eq!(
            out,
            flushed_context(HookEvent::UserPromptSubmit),
            "an owner slower than the old 50ms bound but inside \
             FLUSH_SOCKET_TIMEOUT must still be waited out, or raising the \
             timeout had no effect at this call site"
        );
    }

    #[tokio::test]
    async fn test_post_tool_batch_waits_out_a_slow_owner_within_the_flush_timeout() {
        let recorder = RecordingOwner::start_with_flush_delay(
            Some(DEFAULT_FLUSH_TEXT.to_string()),
            SLOW_FLUSH_DELAY,
        );
        let file = recorder.project_dir().join("a.rs");
        std::fs::write(&file, "fn a() {}").expect("write");
        let out = dispatch_against(
            &json!({
                "hook_event_name": "PostToolBatch",
                "session_id": "s1",
                "tool_calls": [{ "tool_name": "Edit", "tool_input": { "file_path": file.display().to_string() } }]
            }),
            &recorder,
        )
        .await;

        assert_eq!(
            out,
            flushed_context(HookEvent::PostToolBatch),
            "an owner slower than the old 50ms bound but inside \
             FLUSH_SOCKET_TIMEOUT must still be waited out, or raising the \
             timeout had no effect at this call site"
        );
    }

    #[tokio::test]
    async fn test_an_unreachable_socket_produces_no_output_and_exit_zero() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let out = dispatch(
            &json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1" }),
            dir.path(),
        )
        .await;
        assert_eq!(
            out, "",
            "an edit must never fail because diagnostics were unavailable"
        );
    }

    #[tokio::test]
    async fn test_an_unknown_event_produces_no_output() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let out = dispatch(&json!({ "hook_event_name": "Whatever" }), dir.path()).await;
        assert_eq!(out, "");
    }

    #[tokio::test]
    async fn test_a_malformed_payload_produces_no_output() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let out = dispatch_raw("not json at all", dir.path()).await;
        assert_eq!(out, "");
    }

    #[tokio::test]
    async fn test_session_end_sends_an_end_session_request() {
        let recorder = RecordingOwner::start();
        let out = dispatch_against(
            &json!({ "hook_event_name": "SessionEnd", "session_id": "s1" }),
            &recorder,
        )
        .await;
        assert_eq!(out, "");
        let requests = recorder.requests();
        assert_eq!(requests.len(), 1);
        let Request::EndSession { session } = &requests[0] else {
            panic!("expected an end_session request: {:?}", requests[0]);
        };
        assert_eq!(session.as_str(), "s1");
    }

    #[tokio::test]
    async fn test_user_prompt_submit_flushes_and_acknowledges() {
        let recorder = RecordingOwner::start();
        let out = dispatch_against(
            &json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1" }),
            &recorder,
        )
        .await;

        let requests = recorder.requests();
        assert_eq!(
            recorder.ops(),
            vec!["flush".to_string(), "ack".to_string()],
            "a flush with content is acknowledged once its answer is in hand: {requests:?}"
        );
        let Request::Flush { session, .. } = &requests[0] else {
            panic!("expected a flush request: {:?}", requests[0]);
        };
        assert_eq!(session.as_str(), "s1");
        let Request::Ack { session, token, .. } = &requests[1] else {
            panic!("expected an ack request: {:?}", requests[1]);
        };
        assert_eq!(session.as_str(), "s1");
        assert_eq!(
            *token, 1,
            "the acknowledgement names the token the answer carried, so the \
             owner commits that report and not a later one"
        );
        assert_eq!(
            recorder.connections(),
            1,
            "the acknowledgement rides the flush's own connection"
        );

        let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(
            parsed["hookSpecificOutput"]["additionalContext"],
            json!(DEFAULT_FLUSH_TEXT)
        );
    }

    #[tokio::test]
    async fn test_an_empty_flush_context_injects_nothing() {
        let recorder = RecordingOwner::start_with_flush(Some(String::new()));
        let out = dispatch_against(
            &json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1" }),
            &recorder,
        )
        .await;
        assert_eq!(
            out, "",
            "an owner reporting an empty flush must not produce an \
             additionalContext key at all"
        );
    }

    #[tokio::test]
    async fn test_stop_sends_nothing() {
        let recorder = RecordingOwner::start();
        let out = dispatch_against(
            &json!({ "hook_event_name": "Stop", "session_id": "s1" }),
            &recorder,
        )
        .await;
        assert_eq!(out, "");
        assert_eq!(
            recorder.ops(),
            Vec::<String>::new(),
            "Stop's additionalContext continues the conversation, so flushing \
             there would turn every new warning into a keep-working signal"
        );
    }

    #[tokio::test]
    async fn test_only_successful_claude_write_events_claim_paths() {
        let recorder = RecordingOwner::start();
        for (event, tool) in [
            ("PostToolUseFailure", "Edit"),
            ("PostToolUse", "Read"),
            ("PostToolUse", "Edit"),
        ] {
            dispatch_against(
                &json!({
                    "hook_event_name": event, "session_id": "s1",
                    "tool_name": tool, "tool_input": {"file_path": "a.rs"}
                }),
                &recorder,
            )
            .await;
        }
        let requests = recorder.requests();
        assert_eq!(requests.len(), 1);
        assert!(
            matches!(&requests[0], Request::Changed { attributed: true, paths, .. } if paths == &[PathBuf::from("a.rs")])
        );
    }

    #[tokio::test]
    async fn test_a_claude_notebook_edit_claims_its_notebook() {
        let recorder = RecordingOwner::start();
        dispatch_against(
            &json!({
                "hook_event_name": "PostToolUse", "session_id": "s1",
                "tool_name": "NotebookEdit", "tool_input": {"notebook_path": "a.ipynb"}
            }),
            &recorder,
        )
        .await;
        let requests = recorder.requests();
        assert!(
            matches!(&requests[..], [Request::Changed { attributed: true, paths, .. }] if paths == &[PathBuf::from("a.ipynb")]),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn test_post_tool_batch_sends_changed_then_flush() {
        let recorder = RecordingOwner::start();
        let file = recorder.project_dir().join("a.rs");
        std::fs::write(&file, "fn a() {}").expect("write");
        let out = dispatch_against(
            &json!({
                "hook_event_name": "PostToolBatch",
                "session_id": "s1",
                "tool_calls": [
                    { "tool_name": "Read", "tool_input": { "file_path": "read.rs" } },
                    { "tool_name": "Edit", "tool_input": { "file_path": file.display().to_string() } },
                    { "tool_name": "Unknown", "tool_input": { "file_path": "unknown.rs" } }
                ]
            }),
            &recorder,
        )
        .await;

        let requests = recorder.requests();
        assert_eq!(
            recorder.ops(),
            vec![
                "changed".to_string(),
                "flush".to_string(),
                "ack".to_string()
            ],
            "a changed, the flush, then the acknowledgement: {requests:?}"
        );
        let Request::Changed {
            attributed,
            session: changed_session,
            paths,
            event,
            ..
        } = &requests[0]
        else {
            panic!(
                "expected the first request to be changed: {:?}",
                requests[0]
            );
        };
        let Request::Flush {
            session: flush_session,
            ..
        } = &requests[1]
        else {
            panic!("expected the second request to be flush: {:?}", requests[1]);
        };
        assert!(!attributed, "batch results do not expose success status");
        assert_eq!(changed_session.as_str(), "s1");
        assert_eq!(
            *paths,
            vec![file],
            "the batch's own path must reach the changed request"
        );
        assert_eq!(*event, ChangeEvent::Change);
        assert_eq!(flush_session.as_str(), "s1");

        let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(
            parsed["hookSpecificOutput"]["additionalContext"],
            json!(DEFAULT_FLUSH_TEXT),
            "the owner's flush text must reach additionalContext unmodified, \
             not re-rendered, wrapped, or trimmed"
        );
        assert_eq!(
            recorder.connections(),
            1,
            "changed, flush and the acknowledgement travel on one connection: a \
             second connect would be a second chance to find the pipe busy on \
             Windows, and the owner commits nothing until the acknowledgement \
             arrives"
        );
    }

    /// A repository whose `wt` checkout is linked to `main` the way `git
    /// worktree add` links one: `wt/.git` is a file naming an admin directory
    /// under `main/.git/worktrees`, and that directory's `commondir` leads
    /// back to `main/.git`. Returns the enclosing temp dir, which must
    /// outlive both paths.
    fn linked_checkouts_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let root = dunce::canonicalize(dir.path()).expect("canonical temp dir");
        let main = root.join("main");
        std::fs::create_dir(&main).expect("main checkout");
        mark_checkout(&main);
        let admin = main.join(".git").join("worktrees").join("w");
        std::fs::create_dir_all(&admin).expect("admin dir");
        let wt = root.join("wt");
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .expect("gitdir");
        std::fs::write(admin.join("commondir"), "../..\n").expect("commondir");
        std::fs::create_dir(&wt).expect("worktree checkout");
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display()))
            .expect("worktree .git file");
        std::fs::write(main.join("a.rs"), "fn a() {}").expect("main a.rs");
        std::fs::write(wt.join("a.rs"), "fn a() {}").expect("worktree a.rs");
        (dir, main, wt)
    }

    /// A session owner on the `main` checkout and a worktree owner on `wt`,
    /// each bound on the socket its own directory derives.
    struct LinkedOwners {
        _dir: tempfile::TempDir,
        main: PathBuf,
        wt: PathBuf,
        session: RecordingOwner,
        worktree: RecordingOwner,
    }

    fn start_linked_owners(session: OwnerBehavior, worktree: OwnerBehavior) -> LinkedOwners {
        let (dir, main, wt) = linked_checkouts_fixture();
        let session_dir = tempfile::tempdir().expect("a temp dir");
        let session_identity = temp_identity(session_dir.path());
        let session = RecordingOwner::start_on(session_dir, session_identity, session);
        let worktree_dir = tempfile::tempdir().expect("a temp dir");
        let worktree_identity =
            mcpls_core::hooks::identity_for(&wt).expect("identity for the worktree");
        let worktree = RecordingOwner::start_on(worktree_dir, worktree_identity, worktree);
        LinkedOwners {
            _dir: dir,
            main,
            wt,
            session,
            worktree,
        }
    }

    /// Dispatch a Claude Code payload run from the session's `main` checkout.
    async fn dispatch_from_main(owners: &LinkedOwners, payload: &serde_json::Value) -> String {
        dispatch_named(
            Harness::ClaudeCode,
            &payload.to_string(),
            &owners.main,
            Some(&owners.session.identity),
        )
        .await
    }

    /// Dispatch a Codex payload run from the session's `main` checkout.
    async fn dispatch_codex_from_main(
        owners: &LinkedOwners,
        payload: &serde_json::Value,
    ) -> String {
        dispatch_named(
            Harness::Codex,
            &payload.to_string(),
            &owners.main,
            Some(&owners.session.identity),
        )
        .await
    }

    /// The paths of every `changed` request `owner` received, in order.
    fn changed_paths(owner: &RecordingOwner) -> Vec<PathBuf> {
        owner
            .requests()
            .into_iter()
            .filter_map(|request| match request {
                Request::Changed { paths, .. } => Some(paths),
                _ => None,
            })
            .flatten()
            .collect()
    }

    #[tokio::test]
    async fn test_a_worktree_edit_reaches_only_the_worktree_backend() {
        let owners = start_linked_owners(OwnerBehavior::default(), OwnerBehavior::default());
        dispatch_from_main(
            &owners,
            &json!({
                "hook_event_name": "PostToolUse", "session_id": "s1",
                "tool_name": "Edit",
                "tool_input": { "file_path": owners.wt.join("a.rs").display().to_string() }
            }),
        )
        .await;

        assert_eq!(owners.worktree.ops(), vec!["changed".to_string()]);
        assert_eq!(
            changed_paths(&owners.worktree),
            vec![owners.wt.join("a.rs")]
        );
        assert!(
            owners.session.ops().is_empty(),
            "a worktree file must not reach the session's backend: {:?}",
            owners.session.requests()
        );
    }

    #[tokio::test]
    async fn test_a_session_checkout_edit_reaches_the_session_backend() {
        let owners = start_linked_owners(OwnerBehavior::default(), OwnerBehavior::default());
        dispatch_from_main(
            &owners,
            &json!({
                "hook_event_name": "PostToolUse", "session_id": "s1",
                "tool_name": "Edit",
                "tool_input": { "file_path": owners.main.join("a.rs").display().to_string() }
            }),
        )
        .await;

        assert_eq!(owners.session.ops(), vec!["changed".to_string()]);
        assert_eq!(
            changed_paths(&owners.session),
            vec![owners.main.join("a.rs")]
        );
        assert!(
            owners.worktree.ops().is_empty(),
            "a session checkout file must not reach the worktree's backend: {:?}",
            owners.worktree.requests()
        );
    }

    #[tokio::test]
    async fn test_user_prompt_submit_joins_every_worktree_backends_flush() {
        let owners = start_linked_owners(
            OwnerBehavior {
                flush_text: Some("main problem\n".to_string()),
                ..OwnerBehavior::default()
            },
            OwnerBehavior {
                flush_text: Some("worktree problem\n".to_string()),
                ..OwnerBehavior::default()
            },
        );
        let out = dispatch_from_main(
            &owners,
            &json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1" }),
        )
        .await;

        let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
        let context = parsed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("additionalContext");
        let main_at = context.find("main problem");
        let worktree_at = context.find("worktree problem");
        assert!(
            matches!((main_at, worktree_at), (Some(m), Some(w)) if m < w),
            "the session's flush text, then the worktree's: {context:?}"
        );
        assert_eq!(
            owners.session.ops(),
            vec!["flush".to_string(), "ack".to_string()]
        );
        assert_eq!(
            owners.worktree.ops(),
            vec!["flush".to_string(), "ack".to_string()]
        );
    }

    #[tokio::test]
    async fn test_post_tool_batch_sends_a_worktree_path_to_the_worktree_backend() {
        let flushing = || OwnerBehavior {
            flush_text: Some(DEFAULT_FLUSH_TEXT.to_string()),
            ..OwnerBehavior::default()
        };
        let owners = start_linked_owners(flushing(), flushing());
        dispatch_from_main(
            &owners,
            &json!({
                "hook_event_name": "PostToolBatch", "session_id": "s1",
                "tool_calls": [
                    { "tool_name": "Edit", "tool_input": { "file_path": owners.wt.join("a.rs").display().to_string() } }
                ]
            }),
        )
        .await;

        let batch_ops = vec![
            "changed".to_string(),
            "flush".to_string(),
            "ack".to_string(),
        ];
        assert_eq!(owners.worktree.ops(), batch_ops);
        assert_eq!(
            changed_paths(&owners.worktree),
            vec![owners.wt.join("a.rs")]
        );
        assert_eq!(owners.session.ops(), batch_ops);
        assert!(
            changed_paths(&owners.session).is_empty(),
            "the session's backend must not receive the worktree path: {:?}",
            owners.session.requests()
        );
    }

    /// A Codex `apply_patch` `PostToolUse` naming `file` by absolute path, run
    /// from `cwd`.
    fn codex_patch_payload(cwd: &Path, file: &Path) -> serde_json::Value {
        json!({
            "hook_event_name": "PostToolUse",
            "session_id": "s1",
            "cwd": cwd.display().to_string(),
            "tool_name": "apply_patch",
            "tool_input": {
                "command": format!(
                    "*** Begin Patch\n*** Update File: {}\n@@\n-old\n+new\n*** End Patch\n",
                    file.display()
                )
            }
        })
    }

    #[tokio::test]
    async fn test_a_codex_worktree_patch_reaches_the_worktree_backend() {
        let flushing = |text: &str| OwnerBehavior {
            flush_text: Some(text.to_string()),
            ..OwnerBehavior::default()
        };
        let owners =
            start_linked_owners(flushing("main problem\n"), flushing("worktree problem\n"));
        let out = dispatch_codex_from_main(
            &owners,
            &codex_patch_payload(&owners.main, &owners.wt.join("a.rs")),
        )
        .await;

        assert_eq!(
            owners.worktree.ops(),
            vec![
                "changed".to_string(),
                "flush".to_string(),
                "ack".to_string()
            ]
        );
        let worktree_requests = owners.worktree.requests();
        let Request::Changed {
            attributed, paths, ..
        } = &worktree_requests[0]
        else {
            panic!("expected a changed request: {:?}", worktree_requests[0]);
        };
        assert!(*attributed, "a Codex patch is attributed to its agent");
        assert_eq!(*paths, vec![owners.wt.join("a.rs")]);
        assert!(
            changed_paths(&owners.session).is_empty(),
            "the session's backend must not receive the worktree path: {:?}",
            owners.session.requests()
        );
        assert!(
            owners.session.ops().contains(&"flush".to_string()),
            "the session's flush still runs: {:?}",
            owners.session.ops()
        );
        assert!(out.contains("main problem"), "{out:?}");
        assert!(out.contains("worktree problem"), "{out:?}");
    }

    #[tokio::test]
    async fn test_a_codex_session_patch_reaches_the_session_backend() {
        let owners = start_linked_owners(OwnerBehavior::default(), OwnerBehavior::default());
        dispatch_codex_from_main(
            &owners,
            &codex_patch_payload(&owners.main, &owners.main.join("a.rs")),
        )
        .await;

        assert_eq!(
            changed_paths(&owners.session),
            vec![owners.main.join("a.rs")]
        );
        assert!(
            changed_paths(&owners.worktree).is_empty(),
            "a session checkout patch must not reach the worktree's backend: {:?}",
            owners.worktree.requests()
        );
    }

    #[tokio::test]
    async fn test_codex_user_prompt_submit_joins_every_worktree_backends_flush() {
        let owners = start_linked_owners(
            OwnerBehavior {
                flush_text: Some("main problem\n".to_string()),
                ..OwnerBehavior::default()
            },
            OwnerBehavior {
                flush_text: Some("worktree problem\n".to_string()),
                ..OwnerBehavior::default()
            },
        );
        let out = dispatch_codex_from_main(
            &owners,
            &json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": "s1",
                "cwd": owners.main.display().to_string(),
            }),
        )
        .await;

        let parsed: serde_json::Value = serde_json::from_str(&out).expect("json");
        let context = parsed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("additionalContext");
        let main_at = context.find("main problem");
        let worktree_at = context.find("worktree problem");
        assert!(
            matches!((main_at, worktree_at), (Some(m), Some(w)) if m < w),
            "the session's flush text, then the worktree's: {context:?}"
        );
        let flush_ops = vec!["flush".to_string(), "ack".to_string()];
        assert_eq!(owners.session.ops(), flush_ops);
        assert_eq!(owners.worktree.ops(), flush_ops);
    }

    /// A real owner answers `Changed` with `Response::Error` once its
    /// sweeper has stopped taking new paths (ordinarily: shutdown), rather
    /// than silently dropping the path. `PostToolBatch` reads `send_many`'s
    /// responses by position, not by matching the `changed` half's
    /// variant, so an error there must not prevent the `flush` half's
    /// context, arriving over the same connection, from reaching
    /// `additionalContext`.
    #[tokio::test]
    async fn test_a_changed_error_does_not_swallow_the_batch_s_flush() {
        let recorder =
            RecordingOwner::start_with_changed_error(Some(DEFAULT_FLUSH_TEXT.to_string()));
        let file = recorder.project_dir().join("a.rs");
        std::fs::write(&file, "fn a() {}").expect("write");
        let out = dispatch_against(
            &json!({
                "hook_event_name": "PostToolBatch",
                "session_id": "s1",
                "tool_calls": [{ "tool_name": "Edit", "tool_input": { "file_path": file.display().to_string() } }]
            }),
            &recorder,
        )
        .await;

        assert_eq!(
            out,
            flushed_context(HookEvent::PostToolBatch),
            "an error answering changed must not swallow a flush answer \
             that arrived on the same connection: {out}"
        );
    }

    #[tokio::test]
    async fn test_a_tokenless_flush_is_not_acknowledged() {
        let recorder = RecordingOwner::start_with_flush(None);
        let out = dispatch_against(
            &json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1" }),
            &recorder,
        )
        .await;

        assert_eq!(out, "");
        assert_eq!(
            recorder.ops(),
            vec!["flush".to_string()],
            "an answer with no token implies no record change, so there is \
             nothing to acknowledge"
        );
    }

    /// The report is in hand before the acknowledgement is sent, and the
    /// acknowledgement's fate does not gate the print. An owner that hangs
    /// up on it offers the report again next time; losing the report here
    /// would be the one outcome the acknowledgement exists to rule out.
    #[tokio::test]
    async fn test_a_refused_acknowledgement_still_injects_the_context() {
        let recorder =
            RecordingOwner::start_hanging_up_after_flush(Some(DEFAULT_FLUSH_TEXT.to_string()));
        let out = dispatch_against(
            &json!({ "hook_event_name": "UserPromptSubmit", "session_id": "s1" }),
            &recorder,
        )
        .await;

        assert_eq!(
            out,
            flushed_context(HookEvent::UserPromptSubmit),
            "the flush answer was read before the owner hung up, so it is \
             printed: {out}"
        );
    }

    /// The machine a doctor test runs against: a pipe namespace of its
    /// own, and an `mcpls` that resolves, so what the report says about
    /// `PATH` is the test's to decide rather than the runner's. The test
    /// binary stands in for the install, since the only property the
    /// report carries is an absolute path to a real executable.
    fn test_machine(dir: &Path) -> Machine {
        Machine {
            pipe_prefix: test_pipe_prefix(dir),
            mcpls: Some(std::env::current_exe().expect("this test binary's own path")),
        }
    }

    fn test_pipe_prefix(dir: &Path) -> String {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        dir.hash(&mut hasher);
        format!("mcpls-doctor-test-{:016x}-", hasher.finish())
    }

    fn test_socket(dir: &Path, name: &str) -> PathBuf {
        #[cfg(windows)]
        {
            PathBuf::from(format!(r"\\.\pipe\{}{name}", test_pipe_prefix(dir)))
        }
        #[cfg(not(windows))]
        {
            dir.join(name)
        }
    }

    /// The identity `identity_for(project)` would derive, with its socket
    /// and lock moved into `dir`.
    ///
    /// Uses `identity_hash`, since `identity_for` fails on a host whose
    /// runtime directory makes the socket path too long.
    fn local_identity_for(project: &Path, dir: &Path) -> SocketIdentity {
        let hash = mcpls_core::hooks::identity_hash(project).expect("identity hash");
        let socket = test_socket(dir, &format!("{hash}.sock"));
        SocketIdentity {
            lock: dir.join(format!("{hash}.lock")),
            socket,
            hash,
        }
    }

    /// Run the doctor for `project` against a real owner bound on
    /// `project`'s own socket, answering as though it had itself started
    /// in `project` and already served `hooks_seen` hook requests.
    ///
    /// Returns the identity too, so a test can assert the `socket:` line
    /// against the exact path this call bound, not merely that the label
    /// showed up.
    async fn doctor_with_own_owner(project: &Path, hooks_seen: u64) -> (String, SocketIdentity) {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let _owner = RecordingOwner::start_reporting_status(identity.clone(), project, hooks_seen);
        let out = super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text;
        (out, identity)
    }

    /// Run the doctor for `project` with nothing bound anywhere it looks.
    async fn doctor_with_nothing_running(project: &Path) -> (String, SocketIdentity) {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let out = super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text;
        (out, identity)
    }

    /// Run the doctor for `project` where nothing owns `project`'s own
    /// socket, but a real owner is bound for `foreign` in the same
    /// runtime directory the doctor scans.
    ///
    /// This is how a server started in the wrong working directory
    /// actually shows up: a different canonical directory hashes to a
    /// different socket *file*, never to a different hash answering the
    /// same one, since the socket's name is that hash.
    async fn doctor_with_foreign_owner(project: &Path, foreign: &Path) -> String {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let foreign_identity = local_identity_for(foreign, socket_dir.path());
        let _owner = RecordingOwner::start_reporting_status(foreign_identity, foreign, 0);
        super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text
    }

    /// Run the doctor for `project` against several real, unrelated
    /// owners at once, none of which relate to `project`'s own
    /// directory.
    async fn doctor_with_unrelated_owners(project: &Path, others: &[&Path]) -> String {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let _owners: Vec<_> = others
            .iter()
            .map(|other| {
                let other_identity = local_identity_for(other, socket_dir.path());
                RecordingOwner::start_reporting_status(other_identity, other, 0)
            })
            .collect();
        super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text
    }

    /// Run the doctor for `project` where a real owner is running for
    /// `related` (an ancestor or descendant of `project`) alongside
    /// `unreadable` other owners answering a wire shape this build cannot
    /// read.
    ///
    /// The socket names are chosen so the related owner sorts first among
    /// the candidates. The scan probes in sorted order, so a scan that
    /// stopped at the first related answer would reach none of the
    /// unreadable ones, and the count beside the name would be zero.
    async fn doctor_with_related_owner_among_unreadable_ones(
        project: &Path,
        related: &Path,
        unreadable: usize,
    ) -> String {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let related_identity = SocketIdentity {
            socket: test_socket(socket_dir.path(), "aaa-related.sock"),
            ..local_identity_for(related, socket_dir.path())
        };
        let _related = RecordingOwner::start_reporting_status(related_identity, related, 0);
        let others: Vec<_> = (0..unreadable)
            .map(|_| tempfile::tempdir().expect("a temp dir"))
            .collect();
        let _owners: Vec<_> = others
            .iter()
            .enumerate()
            .map(|(i, other)| {
                let other_identity = SocketIdentity {
                    socket: test_socket(socket_dir.path(), &format!("zzz-unreadable-{i}.sock")),
                    ..local_identity_for(other.path(), socket_dir.path())
                };
                RecordingOwner::start_answering_status_with_raw_line(
                    other_identity,
                    r#"{"op":"status","hash":"abc","socket":"x","pid":1,"owner":true}"#,
                )
            })
            .collect();
        super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text
    }

    /// Run the doctor for `project` where the runtime directory holds
    /// `count` other sockets, each with a live owner answering `Status`
    /// with a wire shape this build cannot read. Stands in for other
    /// mcpls processes running a previous protocol version.
    async fn doctor_with_unreadable_foreign_owners(project: &Path, count: usize) -> String {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let others: Vec<_> = (0..count)
            .map(|_| tempfile::tempdir().expect("a temp dir"))
            .collect();
        let _owners: Vec<_> = others
            .iter()
            .map(|other| {
                let other_identity = local_identity_for(other.path(), socket_dir.path());
                RecordingOwner::start_answering_status_with_raw_line(
                    other_identity,
                    r#"{"op":"status","hash":"abc","socket":"x","pid":1,"owner":true}"#,
                )
            })
            .collect();
        super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text
    }

    /// Run the doctor for `project` where the only reachable socket
    /// answers `Status` with `owner: false`, as a forwarding proxy would.
    async fn doctor_with_non_owner(project: &Path, elsewhere: &Path) -> String {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let elsewhere_identity = local_identity_for(elsewhere, socket_dir.path());
        let _owner = RecordingOwner::start_reporting_non_owner(elsewhere_identity, elsewhere);
        super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text
    }

    /// Run the doctor for `project` against a real owner that accepts the
    /// connection and then never answers, standing in for one busy past
    /// the deadline.
    async fn doctor_with_busy_owner(project: &Path) -> String {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let _owner = RecordingOwner::start_silent(identity.clone());
        super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text
    }

    /// The same, with a second, real, related owner also present in the
    /// same runtime directory: proves the foreign scan does not run at
    /// all when this project's own socket is merely busy, rather than
    /// running it and happening not to name the related owner.
    async fn doctor_with_busy_owner_and_related_owner(project: &Path, related: &Path) -> String {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let _busy = RecordingOwner::start_silent(identity.clone());
        let related_identity = local_identity_for(related, socket_dir.path());
        let _related = RecordingOwner::start_reporting_status(related_identity, related, 0);
        super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text
    }

    /// Run the doctor for `project` against a real owner that answers
    /// `Status` with a well-formed `Response::Error`.
    async fn doctor_with_owner_answering_error(project: &Path, message: &str) -> String {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let _owner = RecordingOwner::start_answering_status_with_error(identity.clone(), message);
        super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text
    }

    /// Run the doctor for `project` against a real owner that answers
    /// `Status` with a raw line this build's `Response` cannot parse.
    async fn doctor_with_owner_answering_raw_status(project: &Path, raw_line: &str) -> String {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let _owner =
            RecordingOwner::start_answering_status_with_raw_line(identity.clone(), raw_line);
        super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text
    }

    async fn doctor_with_raw_handshake_reply(project: &Path, raw_line: &str) -> String {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project, socket_dir.path());
        let _owner =
            RecordingOwner::start_answering_handshake_with_raw_line(identity.clone(), raw_line);
        super::doctor_scanning(
            project,
            Examined::ProjectDir,
            &checkout_root(project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text
    }

    /// A directory count says nothing about whether the walk reached the
    /// whole checkout, so the reason it did not has to travel with it: a
    /// partly walked tree otherwise reads exactly like a fully walked one.
    #[test]
    fn test_the_watcher_line_says_when_coverage_is_incomplete() {
        let line = watcher_line(Some(&WatcherStatus {
            watching: true,
            directories: 56,
            unwatched_reason: None,
            incomplete_reason: Some("2 path(s) could not be walked: vendor".to_string()),
        }));

        assert_eq!(
            line,
            "watcher: 56 directories watched; coverage is incomplete: \
             2 path(s) could not be walked: vendor"
        );
    }

    #[test]
    fn test_the_watcher_line_is_plain_when_the_walk_reached_everything() {
        let line = watcher_line(Some(&WatcherStatus {
            watching: true,
            directories: 56,
            unwatched_reason: None,
            incomplete_reason: None,
        }));

        assert_eq!(line, "watcher: 56 directories watched");
    }

    /// Every line asserted by its exact text and position, not merely by
    /// label, and the line count pinned too: a deleted line, a bare label
    /// with its payload dropped, or a value swapped for a look-alike (the
    /// requesting hash for the owner's own, `project_dir` for the
    /// owner's `root`) must all fail this, which `out.contains("server
    /// sees")`-style checks would not have caught.
    #[tokio::test]
    async fn test_doctor_reports_the_live_owners_root_pid_and_hook_activity() {
        let project = tempfile::tempdir().expect("a temp dir");
        mark_checkout(project.path());

        let (out, identity) = doctor_with_own_owner(project.path(), 3).await;
        let hash = mcpls_core::hooks::identity_hash(project.path()).expect("hash");
        let root = mcpls_core::hooks::project_root(project.path()).expect("root");

        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 13, "expected exactly thirteen lines: {out}");
        assert_eq!(lines[11], "watcher: 7 directories watched");
        assert_eq!(lines[0], format!("socket: {}", identity.socket.display()));
        assert_eq!(
            lines[1],
            format!(
                "hook sees: {} (from CLAUDE_PROJECT_DIR)",
                project.path().display()
            )
        );
        assert_eq!(lines[2], format!("root: {} -> {hash}", root.display()));
        assert_eq!(
            lines[3],
            format!("server sees: {} -> {hash}", project.path().display())
        );
        assert_eq!(lines[4], format!("backend pid: {}", std::process::id()));
        assert_eq!(
            lines[5],
            "hooks seen: 3 request(s) since this owner started"
        );
        assert_eq!(lines[6], "backend: mcpls 0.3.9, up 1m1s");
        assert_eq!(lines[7], "sessions: 2 attached (s1, connection-4)");
        assert_eq!(lines[8], "config: 00000000000000ff");
        assert_eq!(lines[9], "language servers: rust (running)");
        assert!(lines[10].starts_with("mcpls on PATH: "));
        assert_eq!(lines[12], "problems: none");
    }

    #[test]
    fn test_backend_lines_for_an_idle_backend() {
        assert_eq!(sessions_line(&[]), "sessions: none attached");
        assert_eq!(servers_line(&[]), "language servers: none");
        assert_eq!(uptime(0), "0s");
        assert_eq!(uptime(3_725_000), "1h2m");
    }

    /// A configuration with one server that serves this checkout and one
    /// that does not, both naming commands nothing on `PATH` provides.
    fn config_with(markers: &[&str], command: &str) -> mcpls_core::ServerConfig {
        let entries: Vec<String> = markers
            .iter()
            .enumerate()
            .map(|(index, marker)| {
                format!(
                    "[[lsp_servers]]\nlanguage_id = \"lang{index}\"\ncommand = \"{command}\"\n\
                     file_patterns = [\"**/*.lang{index}\"]\n\
                     [lsp_servers.heuristics]\nproject_markers = [\"{marker}\"]\n"
                )
            })
            .collect();
        toml::from_str(&entries.join("\n")).expect("a configuration")
    }

    /// A configured server the backend never mentions is the pair a
    /// reader cannot otherwise tell apart, and the whole reason the doctor
    /// reads the configuration rather than only the backend's answer.
    #[test]
    fn test_a_server_that_does_not_apply_here_is_told_from_one_that_is_not_installed() {
        let project = tempfile::tempdir().expect("a temp dir");
        std::fs::write(project.path().join("present.marker"), "").expect("marker");
        let config = config_with(
            &["present.marker", "absent.marker"],
            "mcpls-no-such-language-server",
        );

        let requested = ["lang0".to_string(), "lang1".to_string()].into();
        let reports = server_reports(&[], Some(&config), &requested, project.path());
        let line = servers_line(&reports);

        assert!(
            line.contains("lang0 (not installed: mcpls-no-such-language-server is not on PATH)"),
            "{line}"
        );
        assert!(line.contains("lang1 (not applicable here)"), "{line}");

        let problems: Vec<&str> = reports
            .iter()
            .filter_map(|report| report.problem.as_deref())
            .collect();
        assert_eq!(
            problems,
            vec![
                "your configuration asks for lang0 and mcpls-no-such-language-server is not \
                 installed"
            ],
            "only the server that would serve this checkout is a fault"
        );
    }

    /// Nobody asked for the built-ins, and no developer installs a server
    /// for every ecosystem mcpls knows, so their absence is a fact on the
    /// report rather than something that fails the run.
    #[test]
    fn test_a_missing_builtin_nobody_configured_is_reported_without_being_a_fault() {
        let project = tempfile::tempdir().expect("a temp dir");
        std::fs::write(project.path().join("present.marker"), "").expect("marker");
        let config = config_with(&["present.marker"], "mcpls-no-such-language-server");

        let reports = server_reports(&[], Some(&config), &BTreeSet::new(), project.path());

        assert!(
            servers_line(&reports).contains("lang0 (not installed"),
            "the state is still on the report"
        );
        assert!(
            reports.iter().all(|report| report.problem.is_none()),
            "a server no configuration file named is not a fault"
        );
    }

    /// A server the backend already reports on keeps the backend's own
    /// state: the backend knows whether it started, and this build does
    /// not.
    #[test]
    fn test_a_running_server_keeps_the_state_the_backend_reported() {
        let project = tempfile::tempdir().expect("a temp dir");
        std::fs::write(project.path().join("present.marker"), "").expect("marker");
        let config = config_with(&["present.marker"], "mcpls-no-such-language-server");

        let reports = server_reports(
            &[status("lang0", ServerLifecycle::Running)],
            Some(&config),
            &BTreeSet::new(),
            project.path(),
        );

        let line = servers_line(&reports);
        assert!(line.contains("lang0 (running)"), "{line}");
        assert!(reports.iter().all(|report| report.problem.is_none()));
    }

    /// An installed server's command resolves to a real file, which is
    /// what tells `installed` from `not installed`.
    #[test]
    fn test_a_server_whose_command_is_installed_reads_as_installed() {
        let project = tempfile::tempdir().expect("a temp dir");
        std::fs::write(project.path().join("present.marker"), "").expect("marker");
        let exe = std::env::current_exe().expect("this test binary");
        let config = config_with(
            &["present.marker"],
            &exe.display().to_string().replace('\\', "\\\\"),
        );

        let reports = server_reports(&[], Some(&config), &BTreeSet::new(), project.path());

        let line = servers_line(&reports);
        assert!(line.contains("lang0 (installed)"), "{line}");
        assert!(reports.iter().all(|report| report.problem.is_none()));
    }

    /// A bare command name is resolved the way the shell would, which on
    /// Windows means trying the `PATHEXT` suffixes an npm shim carries.
    #[test]
    fn test_a_bare_command_resolves_against_path_and_its_extensions() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let name = if cfg!(windows) {
            "some-server.cmd"
        } else {
            "some-server"
        };
        let installed = dir.path().join(name);
        std::fs::write(&installed, "").expect("the server");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o755))
                .expect("executable");
        }
        let path = std::ffi::OsString::from(dir.path());
        let path_ext = std::ffi::OsString::from(".COM;.EXE;.BAT;.CMD");

        // The extension comes back spelled the way `PATHEXT` spells it,
        // which is upper case on a default Windows install.
        let found = resolve_program_in(&path, Some(&path_ext), "some-server")
            .expect("the installed server");
        assert_eq!(
            found.display().to_string().to_lowercase(),
            installed.display().to_string().to_lowercase()
        );
        assert!(resolve_program_in(&path, Some(&path_ext), "absent-server").is_none());
    }

    /// A command spelling a path is that file or nothing; `PATH` never
    /// enters into it.
    #[test]
    fn test_a_command_naming_a_path_is_taken_as_that_path() {
        let exe = std::env::current_exe().expect("this test binary");
        let empty = std::ffi::OsString::new();

        assert!(resolve_program_in(&empty, None, &exe.display().to_string()).is_some());
        assert!(
            resolve_program_in(&empty, None, &exe.join("nope").display().to_string()).is_none()
        );
    }

    /// A Windows binary cannot open the Linux paths a WSL checkout hands
    /// it, so the drives WSL mounts are not searched for one. `/mnt/wsl`
    /// is WSL's own Linux-side mount and stays.
    #[test]
    fn test_wsl_searches_no_windows_drive_for_a_linux_checkout() {
        let path = std::env::join_paths([
            "/home/me/.cargo/bin",
            "/mnt/c/Program Files/nodejs",
            "/mnt/wsl/tools",
            "/usr/bin",
            "/mnt/d/bin",
        ])
        .expect("a PATH");

        let searched = searched_path(&path, true, Path::new("/home/me/project"));

        assert_eq!(
            std::env::split_paths(&searched).collect::<Vec<_>>(),
            ["/home/me/.cargo/bin", "/mnt/wsl/tools", "/usr/bin"].map(PathBuf::from)
        );
    }

    /// A checkout on a Windows drive, or any checkout off WSL, keeps the
    /// whole `PATH`.
    #[test]
    fn test_the_whole_path_is_searched_off_wsl_or_from_a_windows_drive() {
        let path = std::env::join_paths(["/usr/bin", "/mnt/c/Windows"]).expect("a PATH");

        assert_eq!(
            searched_path(&path, true, Path::new("/mnt/c/Users/me/project")),
            path
        );
        assert_eq!(
            searched_path(&path, false, Path::new("/home/me/project")),
            path
        );
    }

    #[test]
    fn test_the_servers_line_names_a_state_beside_each_server() {
        let servers = vec![
            status("rust", ServerLifecycle::Running),
            status("typescript", ServerLifecycle::Idle),
            status("lua", ServerLifecycle::NotInstalled),
        ];
        assert_eq!(
            servers_line(&server_reports(
                &servers,
                None,
                &BTreeSet::new(),
                Path::new("/nowhere")
            )),
            "language servers: rust (running), typescript (idle), lua (not installed)"
        );
    }

    #[test]
    fn test_the_servers_line_renders_every_lifecycle_state() {
        let servers: Vec<ServerStatus> = ServerLifecycle::iter()
            .map(|state| status("language", state))
            .collect();
        assert_eq!(
            servers_line(&server_reports(
                &servers,
                None,
                &BTreeSet::new(),
                Path::new("/nowhere")
            )),
            "language servers: language (idle), language (starting), language (running), language (not installed), language (failed), language (stopped)"
        );
    }

    /// The doctor prints the backend's fingerprint beside the one this
    /// build loads for the checkout, and says when they differ.
    #[test]
    fn test_the_config_line_marks_a_mismatch() {
        assert_eq!(
            config_line("00000000000000ff", None),
            "config: 00000000000000ff"
        );
        assert_eq!(
            config_line("00000000000000ff", Some("00000000000000ff")),
            "config: 00000000000000ff, matches this build's"
        );
        assert_eq!(
            config_line("00000000000000ff", Some("0000000000000001")),
            "config: 00000000000000ff, differs from this build's 0000000000000001; the backend's is in effect"
        );
    }

    /// A `Status` that does not claim ownership describes some other
    /// process's session, so its root and pid must not be printed as this
    /// project's: a reader would go after the wrong process. The foreign
    /// scan already requires `owner: true`; the own-socket arm now does
    /// too, and the answer falls into the line already written for an
    /// owner that answered with something else.
    #[tokio::test]
    async fn test_doctor_does_not_read_a_non_owner_answer_as_this_projects_owner() {
        let project = tempfile::tempdir().expect("a temp dir");
        mark_checkout(project.path());
        let other = tempfile::tempdir().expect("a temp dir");
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project.path(), socket_dir.path());
        let _proxy = RecordingOwner::start_reporting_non_owner(identity.clone(), other.path());

        let out = super::doctor_scanning(
            project.path(),
            Examined::ProjectDir,
            &checkout_root(project.path()),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text;

        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 9, "expected exactly nine lines: {out}");
        assert_eq!(lines[7], "watcher: unknown; no backend answered");
        assert_eq!(
            lines[3],
            format!(
                "server sees: an owner answered, but not with its own status: {:?}",
                Response::Status {
                    hash: mcpls_core::hooks::identity_hash(other.path()).expect("hash"),
                    socket: PathBuf::new(),
                    pid: std::process::id(),
                    owner: false,
                    root: other.path().to_path_buf(),
                    hooks_seen: 0,
                    version: "0.3.9".to_string(),
                    uptime_ms: 61_000,
                    sessions: vec!["s1".to_string(), "connection-4".to_string()],
                    servers: vec![status("rust", ServerLifecycle::Running)],
                    config_fingerprint: "00000000000000ff".to_string(),
                    watcher: Box::new(WatcherStatus::default()),
                }
            )
        );
        assert_eq!(lines[4], super::BACKEND_PID_UNKNOWN);
    }

    /// A server that started moments ago, or just took over from a
    /// previous owner, reads exactly like one nobody ever registered. The
    /// old wording asserted "may not be registered" on this state, which
    /// is a false alarm against a perfectly healthy, freshly started
    /// owner; the doctor cannot tell the two apart and must not guess
    /// which one it is looking at.
    #[tokio::test]
    async fn test_doctor_states_zero_hooks_seen_without_claiming_the_plugin_is_unregistered() {
        let project = tempfile::tempdir().expect("a temp dir");

        let (out, _identity) = doctor_with_own_owner(project.path(), 0).await;

        assert!(
            !out.contains("may not be registered") && !out.contains("may be unregistered"),
            "a live, reachable owner that has never been sent a hook is \
             indistinguishable from one that started a moment ago; \
             asserting non-registration here is a guess dressed as a \
             finding: {out}"
        );
        assert!(
            out.contains(
                "hooks seen: none since this owner started; send a prompt or \
                 make an edit in your Claude Code session for this project, \
                 then run the doctor again; if it is still none after that, \
                 the plugin's hooks are not reaching this server"
            ),
            "the doctor must still state the count as a fact, hand the \
             reader the action that resolves the ambiguity, and say what a \
             still-zero count after that action means: {out}"
        );
    }

    #[tokio::test]
    async fn test_doctor_reports_no_owner_when_nothing_is_reachable_anywhere() {
        let project = tempfile::tempdir().expect("a temp dir");
        mark_checkout(project.path());

        let (out, identity) = doctor_with_nothing_running(project.path()).await;
        let hash = mcpls_core::hooks::identity_hash(project.path()).expect("hash");
        let root = mcpls_core::hooks::project_root(project.path()).expect("root");

        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 9, "expected exactly nine lines: {out}");
        assert_eq!(lines[7], "watcher: unknown; no backend answered");
        assert_eq!(lines[0], format!("socket: {}", identity.socket.display()));
        assert_eq!(
            lines[1],
            format!(
                "hook sees: {} (from CLAUDE_PROJECT_DIR)",
                project.path().display()
            )
        );
        assert_eq!(lines[2], format!("root: {} -> {hash}", root.display()));
        assert_eq!(
            lines[3],
            "server sees: no owner; nothing is listening on this project's socket"
        );
        assert_eq!(lines[4], "backend pid: none");
        assert_eq!(lines[5], "language servers: none");
        assert!(lines[6].starts_with("mcpls on PATH: "));
        assert_eq!(lines[8], "problems: none");
    }

    #[tokio::test]
    async fn test_doctor_names_a_linked_worktrees_backend_when_none_runs() {
        let (_dir, main, wt) = linked_checkouts_fixture();

        let (out, _identity) = doctor_with_nothing_running(&main).await;
        let wt_hash = mcpls_core::hooks::identity_hash(&wt).expect("hash for the worktree");

        assert!(
            out.lines().any(|line| {
                line == format!(
                    "worktree backend: {} -> {wt_hash} (no backend)",
                    wt.display()
                )
            }),
            "expected the linked worktree's backend line: {out}"
        );
    }

    #[tokio::test]
    async fn test_doctor_names_a_running_linked_worktree_backend() {
        let (_dir, main, wt) = linked_checkouts_fixture();
        let wt_identity = mcpls_core::hooks::identity_for(&wt).expect("identity for the worktree");
        let _owner = RecordingOwner::start_reporting_status(wt_identity, &wt, 0);

        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(&main, socket_dir.path());
        let out = super::doctor_scanning(
            &main,
            Examined::ProjectDir,
            &checkout_root(&main),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text;

        assert!(
            out.lines().any(|line| line
                .starts_with(&format!("worktree backend: {} -> ", wt.display()))
                && line.ends_with("(running)")),
            "expected the running linked worktree's backend line: {out}"
        );
    }

    /// Named for what it still proves. It used to assert the local watch
    /// scan ran against the checkout root rather than the start directory;
    /// the watching is the backend's now, and what survives is the
    /// identity resolution that scan depended on.
    #[tokio::test]
    async fn test_doctor_resolves_the_checkout_root_from_a_nested_start() {
        let project = tempfile::tempdir().expect("project dir");
        let root = dunce::canonicalize(project.path()).expect("canonical root");
        mark_checkout(&root);
        let nested = root.join("src");
        std::fs::create_dir(&nested).expect("start dir");
        std::fs::write(root.join("README.md"), "project").expect("root file");
        let socket_dir = tempfile::tempdir().expect("socket dir");
        let identity = local_identity_for(&root, socket_dir.path());

        let out = super::doctor_scanning(
            &nested,
            Examined::ProjectDir,
            &checkout_root(&nested),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text;

        let lines: Vec<_> = out.lines().collect();
        assert_eq!(
            lines[1],
            format!("hook sees: {} (from CLAUDE_PROJECT_DIR)", nested.display())
        );
        assert_eq!(
            lines[2],
            format!("root: {} -> {}", root.display(), identity.hash)
        );
        assert!(
            lines.contains(&"watcher: unknown; no backend answered"),
            "nothing is bound here, so no backend can have reported a watcher: {out}"
        );
    }

    /// The runtime location only exists once an owner has bound there,
    /// so its absence is the ordinary shape of a machine mcpls has never
    /// run on, not a scan failure. This is the first thing a new
    /// install's first doctor run would see.
    #[tokio::test]
    async fn test_doctor_reports_a_clean_no_owner_when_the_runtime_location_was_never_created() {
        let project = tempfile::tempdir().expect("a temp dir");
        let never_created = project.path().join("does-not-exist-mcpls-dir");
        let identity = local_identity_for(project.path(), &never_created);

        let out = super::doctor_scanning(
            project.path(),
            Examined::ProjectDir,
            &checkout_root(project.path()),
            &identity,
            &test_machine(&never_created),
            None,
        )
        .await
        .text;

        assert_eq!(
            out.lines()
                .find(|line| line.starts_with("server sees: "))
                .expect("a server-sees line is always printed"),
            "server sees: no owner; nothing is listening on this project's socket",
            "a machine where mcpls has never bound must not be reported as \
             a scan failure: {out}"
        );
    }

    /// A server started one level up or down from `CLAUDE_PROJECT_DIR` is
    /// exactly the shape a directory disagreement takes in reality, so the
    /// foreign owner here lives in a subdirectory of `project`, not an
    /// unrelated tempdir: only that relationship earns the specific,
    /// named answer.
    #[tokio::test]
    async fn test_doctor_finds_a_related_foreign_owner_running_for_a_different_directory() {
        let project = tempfile::tempdir().expect("a temp dir");
        let nested = project.path().join("nested");
        std::fs::create_dir(&nested).expect("mkdir");

        let out = doctor_with_foreign_owner(project.path(), &nested).await;

        let server_sees = out
            .lines()
            .find(|line| line.starts_with("server sees: "))
            .expect("a server-sees line is always printed");
        assert_eq!(
            server_sees,
            format!(
                "server sees: no owner for this directory; an mcpls is running \
                 for {} (pid {}) instead",
                nested.display(),
                std::process::id()
            ),
            "a server started in a different directory than CLAUDE_PROJECT_DIR \
             is the failure this command exists to diagnose, and printing \
             plain 'no owner' here would make it indistinguishable from \
             nothing running at all: {out}"
        );
        assert!(
            out.contains("backend pid: none"),
            "the foreign pid belongs in the server-sees line; backend pid \
             reports whether THIS project's own socket has an owner, which \
             it does not: {out}"
        );
    }

    /// The old behaviour named whichever owner `read_dir` happened to
    /// list first, so a developer with several unrelated projects open
    /// could be told a healthy, unrelated server was the reason their own
    /// hooks were dead. This must not happen: an owner sharing no
    /// ancestor/descendant relationship with `project_dir` is reported as
    /// a count, never as a name.
    #[tokio::test]
    async fn test_doctor_does_not_accuse_an_unrelated_project_of_being_the_reason() {
        let project = tempfile::tempdir().expect("a temp dir");
        let innocent = tempfile::tempdir().expect("a temp dir");

        let out = doctor_with_foreign_owner(project.path(), innocent.path()).await;

        assert!(
            !out.contains(&innocent.path().display().to_string()),
            "an unrelated project's server has nothing to do with this \
             project's own silence; naming it sends the reader to debug a \
             server that is not the problem, which is worse than the plain \
             ambiguity it would replace: {out}"
        );
        assert_eq!(
            out.lines()
                .find(|line| line.starts_with("server sees: "))
                .expect("a server-sees line is always printed"),
            "server sees: no owner for this directory; 1 other mcpls \
             instance is running, none for this directory or a parent of it",
            "{out}"
        );
    }

    /// The scan's whole job is telling "nothing is running" apart from
    /// "something is running that explains this". A candidate that
    /// accepts a connection and then answers in a shape this build cannot
    /// read is running, and an mcpls on a previous protocol version is
    /// the likeliest way to be one. Counting it as nothing turns the
    /// scan's most confident sentence into its most wrong one: several
    /// live processes reported as an empty runtime directory.
    #[tokio::test]
    async fn test_doctor_counts_a_live_but_unreadable_socket_as_something_running() {
        let project = tempfile::tempdir().expect("a temp dir");

        let out = doctor_with_unreadable_foreign_owners(project.path(), 4).await;

        let server_sees = out
            .lines()
            .find(|line| line.starts_with("server sees: "))
            .expect("a server-sees line is always printed");
        assert!(
            server_sees.contains(
                "4 other mcpls sockets are live but did not answer a \
                 status request this build could read"
            ),
            "four processes were listening; the scan probed all four and \
             could not read any of them, which is a fact it must report \
             rather than discard: {out}"
        );
    }

    /// Naming an owner is the scan's most specific claim, and it is the
    /// one variant that could have been built without ever finishing the
    /// scan. If it were, the live-but-unreadable candidates listed after
    /// the named one would vanish, and whether they did would depend on
    /// the order the runtime directory happened to return its entries in:
    /// the same answer, from the same machine, differing run to run.
    #[tokio::test]
    async fn test_doctor_counts_unreadable_sockets_even_when_it_names_an_owner() {
        let parent = tempfile::tempdir().expect("a temp dir");
        let project = parent.path().join("child");
        std::fs::create_dir(&project).expect("create the child directory");

        let out = doctor_with_related_owner_among_unreadable_ones(&project, parent.path(), 3).await;

        let server_sees = out
            .lines()
            .find(|line| line.starts_with("server sees: "))
            .expect("a server-sees line is always printed");
        assert!(
            server_sees.contains(&format!(
                "an mcpls is running for {}",
                parent.path().display()
            )),
            "the related owner is still the headline: {out}"
        );
        assert!(
            server_sees.contains(
                "3 other mcpls sockets are live but did not answer a status request \
                 this build could read"
            ),
            "three other sockets were live and unreadable, and the scan \
             probed all of them before answering: {out}"
        );
    }

    /// The scan now runs to the cap rather than stopping at the first
    /// related answer, so a second related owner is a fact it holds. The
    /// name it prints is whichever sorted first, and reporting only that
    /// one presents a pick as the sole candidate.
    #[tokio::test]
    async fn test_doctor_says_a_named_owner_was_one_of_several_related_ones() {
        let parent = tempfile::tempdir().expect("a temp dir");
        let child = parent.path().join("child");
        let project = child.join("grandchild");
        std::fs::create_dir_all(&project).expect("create the project directory");

        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(&project, socket_dir.path());
        let first = SocketIdentity {
            socket: test_socket(socket_dir.path(), "aaa-first.sock"),
            ..local_identity_for(parent.path(), socket_dir.path())
        };
        let second = SocketIdentity {
            socket: test_socket(socket_dir.path(), "bbb-second.sock"),
            ..local_identity_for(&child, socket_dir.path())
        };
        let _first = RecordingOwner::start_reporting_status(first, parent.path(), 0);
        let _second = RecordingOwner::start_reporting_status(second, &child, 0);

        let out = super::doctor_scanning(
            &project,
            Examined::ProjectDir,
            &checkout_root(&project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text;

        let server_sees = out
            .lines()
            .find(|line| line.starts_with("server sees: "))
            .expect("a server-sees line is always printed");
        assert_eq!(
            server_sees,
            format!(
                "server sees: no owner for this directory; an mcpls is running for {} \
                 (pid {}) instead; 1 other mcpls instance also relates to this directory",
                parent.path().display(),
                std::process::id()
            ),
            "the scan saw two owners that could explain this directory's \
             silence and named one of them: {out}"
        );
    }

    /// The counts printed beside a named owner are bounded by the same
    /// candidate cap as every other variant's, so the same disclosure
    /// belongs on this line. Without it one clause reads as a total here
    /// and as a floor two variants over, from identical evidence.
    #[tokio::test]
    async fn test_doctor_admits_a_truncated_scan_even_when_it_names_an_owner() {
        let parent = tempfile::tempdir().expect("a temp dir");
        let project = parent.path().join("child");
        std::fs::create_dir_all(&project).expect("create the project directory");

        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(&project, socket_dir.path());
        let related = SocketIdentity {
            socket: test_socket(socket_dir.path(), "aaa-related.sock"),
            ..local_identity_for(parent.path(), socket_dir.path())
        };
        let _related = RecordingOwner::start_reporting_status(related, parent.path(), 0);
        // Sorted after the related owner, so the cap cuts these rather
        // than the answer the line is built from.
        #[cfg(not(windows))]
        for i in 0..MAX_FOREIGN_CANDIDATES + 4 {
            std::fs::write(socket_dir.path().join(format!("zzz-stale-{i}.sock")), b"")
                .expect("write");
        }
        #[cfg(windows)]
        let _others: Vec<_> = (0..MAX_FOREIGN_CANDIDATES + 4)
            .map(|i| {
                let other = SocketIdentity {
                    socket: test_socket(socket_dir.path(), &format!("zzz-non-owner-{i}.sock")),
                    ..identity.clone()
                };
                RecordingOwner::start_reporting_non_owner(other, parent.path())
            })
            .collect();

        let out = super::doctor_scanning(
            &project,
            Examined::ProjectDir,
            &checkout_root(&project),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text;

        let server_sees = out
            .lines()
            .find(|line| line.starts_with("server sees: "))
            .expect("a server-sees line is always printed");
        assert!(
            server_sees.ends_with("; more may exist beyond the scan's limit"),
            "the cap bounds this scan as much as any other, and the line \
             must say so wherever it applies: {out}"
        );
    }

    /// `none` is the doctor's token for nothing holding the socket. Every
    /// arm reached by an accepted connection has an owner that simply did
    /// not name its process, which sends a reader somewhere else entirely.
    #[tokio::test]
    async fn test_doctor_says_the_pid_is_unknown_when_an_owner_exists() {
        let project = tempfile::tempdir().expect("a temp dir");

        let unreadable = doctor_with_owner_answering_raw_status(
            project.path(),
            r#"{"op":"status","hash":"abc","socket":"x","pid":1,"owner":true}"#,
        )
        .await;
        let wrong_shape = doctor_with_owner_answering_raw_status(
            project.path(),
            r#"{"op":"changed","queued":0}"#,
        )
        .await;
        let errored = doctor_with_owner_answering_error(project.path(), "not right now").await;

        for out in [&unreadable, &wrong_shape, &errored] {
            assert_eq!(
                out.lines()
                    .find(|line| line.starts_with("backend pid: "))
                    .expect("a backend pid line is always printed"),
                "backend pid: unknown",
                "something answered on this socket, so there is an owner; \
                 saying `none` here means the same word carries both \
                 'nobody is there' and 'somebody is there but did not say \
                 who': {out}"
            );
        }
    }

    /// The scan's cap means it may not reach every candidate, so which
    /// ones it reaches decides the answer. Left in `read_dir` order that
    /// is the filesystem's choice, and two runs against an unchanged
    /// machine could print different things. Deleting the sort cannot be
    /// caught by a doctor-level test: it makes the answer arbitrary
    /// rather than wrong, so a test asserting one answer merely becomes
    /// flaky. This asserts the order itself.
    #[cfg(unix)]
    #[test]
    fn test_the_candidate_scan_returns_a_stable_order() {
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        for name in ["m.sock", "a.sock", "z.sock", "b.sock"] {
            std::fs::write(socket_dir.path().join(name), b"").expect("write");
        }
        let identity = SocketIdentity {
            socket: socket_dir.path().join("own.sock"),
            lock: socket_dir.path().join("own.lock"),
            hash: "own".to_string(),
        };

        let candidates = super::foreign_candidates(&identity, &test_pipe_prefix(socket_dir.path()))
            .expect("the scan");

        let names: Vec<_> = candidates
            .iter()
            .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
            .collect();
        assert_eq!(
            names,
            ["a.sock", "b.sock", "m.sock", "z.sock"],
            "{candidates:?}"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn test_pipe_scan_is_sorted_and_confined_to_its_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let identity = local_identity_for(dir.path(), dir.path());
        let paths: Vec<_> = ["m", "a", "z", "b"]
            .iter()
            .map(|name| test_socket(dir.path(), name))
            .collect();
        let _pipes: Vec<_> = paths.iter().map(|path| bind_owner(path)).collect();
        let _foreign = bind_owner(&test_socket(other.path(), "a"));
        let _own = bind_owner(&identity.socket);
        let mut expected = paths;
        expected.sort();
        for _ in 0..2 {
            assert_eq!(
                super::foreign_candidates(&identity, &test_pipe_prefix(dir.path())).unwrap(),
                expected
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn test_doctor_reports_a_saturated_pipe_as_busy_then_recovers() {
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
        let dir = tempfile::tempdir().unwrap();
        let identity = local_identity_for(dir.path(), dir.path());
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .create(&identity.socket)
            .unwrap();
        let client = ClientOptions::new().open(&identity.socket).unwrap();
        server.connect().await.unwrap();
        let machine = test_machine(dir.path());
        let out = super::doctor_scanning(
            dir.path(),
            Examined::ProjectDir,
            &checkout_root(dir.path()),
            &identity,
            &machine,
            None,
        )
        .await
        .text;
        assert!(
            out.contains(
                "server sees: a socket answered nothing within 50ms; an owner may be busy"
            ),
            "{out}"
        );
        assert!(out.contains("backend pid: unknown"), "{out}");
        assert!(!out.contains("server sees: no owner"), "{out}");
        drop(client);
        drop(server);
        tokio::task::yield_now().await;
        let _owner = RecordingOwner::start_reporting_status(identity.clone(), dir.path(), 1);
        let out = super::doctor_scanning(
            dir.path(),
            Examined::ProjectDir,
            &checkout_root(dir.path()),
            &identity,
            &machine,
            None,
        )
        .await
        .text;
        assert!(
            out.contains(&format!("backend pid: {}", std::process::id())),
            "{out}"
        );
        assert!(
            out.contains("hooks seen: 1 request(s) since this owner started"),
            "{out}"
        );
    }

    /// Whether a suite run exercises the found branch, the missing one,
    /// or only one of them is otherwise a property of the host's `PATH`.
    #[test]
    fn test_the_path_line_reports_both_outcomes() {
        assert_eq!(
            super::on_path_line(Some(Path::new("/usr/local/bin/mcpls"))),
            "mcpls on PATH: /usr/local/bin/mcpls; launch not checked"
        );
        assert_eq!(
            super::on_path_line(None),
            "mcpls on PATH: not found",
            "hooks invoke mcpls by name, so this line is the whole warning \
             that every hook is silently doing nothing"
        );
    }

    /// The singular form of the same clause, which the plural one does
    /// not cover: a count formatted with the wrong noun reads as a bug in
    /// the tool rather than the state of the machine.
    #[tokio::test]
    async fn test_doctor_reports_a_single_unreadable_socket_in_the_singular() {
        let project = tempfile::tempdir().expect("a temp dir");

        let out = doctor_with_unreadable_foreign_owners(project.path(), 1).await;

        assert_eq!(
            out.lines()
                .find(|line| line.starts_with("server sees: "))
                .expect("a server-sees line is always printed"),
            "server sees: no owner; nothing is listening on this project's socket; \
             1 other mcpls socket is live but did not answer a status request this \
             build could read",
            "{out}"
        );
    }

    /// An owner that answers this project's own socket with a valid
    /// response of the wrong kind is neither unreachable nor unreadable.
    /// The answer itself is the whole diagnostic value of the line, so it
    /// is asserted alongside the prose rather than left removable.
    #[tokio::test]
    async fn test_doctor_reports_an_answer_that_is_not_a_status() {
        let project = tempfile::tempdir().expect("a temp dir");

        let out = doctor_with_owner_answering_raw_status(
            project.path(),
            r#"{"op":"changed","queued":0}"#,
        )
        .await;

        let server_sees = out
            .lines()
            .find(|line| line.starts_with("server sees: "))
            .expect("a server-sees line is always printed");
        assert!(
            server_sees.contains("answered, but not with its own status"),
            "an owner that answered the wrong response is a different \
             fact from one that could not be read and one that said \
             nothing: {out}"
        );
        assert!(
            server_sees.contains("queued: 0"),
            "the response the owner actually sent is what makes this line \
             worth reading; without it the reader learns only that \
             something unexpected happened: {out}"
        );
    }

    /// A backend of another build refuses the doctor's handshake. Its reply
    /// still names the build and pid, which is what a reader needs.
    #[tokio::test]
    async fn test_doctor_reports_a_refusing_backends_build_and_pid() {
        use mcpls_core::backend::{HandshakeReply, Refusal};

        let project = tempfile::tempdir().expect("a temp dir");
        mark_checkout(project.path());
        let mut reply = HandshakeReply::new(3, Some(Refusal::Build));
        reply.version = "0.0.1".to_string();
        reply.pid = 4242;
        let raw = serde_json::to_string(&reply).expect("serialize");
        let out = doctor_with_raw_handshake_reply(project.path(), &raw).await;

        assert!(
            out.contains("server sees: mcpls 0.0.1 refused this build"),
            "{out}"
        );
        assert!(out.contains("backend pid: 4242"), "{out}");
    }

    /// The singular count had a test; the plural sentence did not, and
    /// replacing it entirely leaves every other test green.
    #[tokio::test]
    async fn test_doctor_reports_a_plural_count_of_unrelated_owners() {
        let project = tempfile::tempdir().expect("a temp dir");
        let other_a = tempfile::tempdir().expect("a temp dir");
        let other_b = tempfile::tempdir().expect("a temp dir");

        let out =
            doctor_with_unrelated_owners(project.path(), &[other_a.path(), other_b.path()]).await;

        assert_eq!(
            out.lines()
                .find(|line| line.starts_with("server sees: "))
                .expect("a server-sees line is always printed"),
            "server sees: no owner for this directory; 2 other mcpls \
             instances are running, none for this directory or a parent of it",
            "{out}"
        );
    }

    /// Past `MAX_FOREIGN_CANDIDATES`, the scan has not actually examined
    /// every socket in the runtime location, so it must not claim none of
    /// them relate to this project: that is a positive claim the
    /// truncated scan never earned.
    #[tokio::test]
    async fn test_doctor_admits_the_scan_was_truncated_past_its_candidate_limit() {
        let project = tempfile::tempdir().expect("a temp dir");
        let others: Vec<_> = (0..=MAX_FOREIGN_CANDIDATES)
            .map(|_| tempfile::tempdir().expect("a temp dir"))
            .collect();
        let other_paths: Vec<&Path> = others.iter().map(tempfile::TempDir::path).collect();

        let out = doctor_with_unrelated_owners(project.path(), &other_paths).await;

        assert_eq!(
            out.lines()
                .find(|line| line.starts_with("server sees: "))
                .expect("a server-sees line is always printed"),
            format!(
                "server sees: no owner for this directory; {MAX_FOREIGN_CANDIDATES} \
                 other mcpls instances are running, none for this directory or a parent \
                 of it; more may exist beyond the scan's limit"
            ),
            "with more candidates than the scan examines, it must not assert \
             an absence it never established; and the count is how many \
             answered, never how many were looked at: {out}"
        );
    }

    /// The same overreach, but for the case where nothing among the
    /// examined candidates answered at all rather than answering
    /// unrelated: `ForeignOwners::None` must carry `truncated` too, not
    /// only `Unrelated`.
    #[tokio::test]
    async fn test_doctor_admits_a_truncated_scan_found_nothing_conclusively() {
        let project = tempfile::tempdir().expect("a temp dir");
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project.path(), socket_dir.path());
        #[cfg(not(windows))]
        for i in 0..MAX_FOREIGN_CANDIDATES + 4 {
            std::fs::write(socket_dir.path().join(format!("stale-{i}.sock")), b"").expect("write");
        }
        #[cfg(windows)]
        let _others: Vec<_> = (0..MAX_FOREIGN_CANDIDATES + 4)
            .map(|i| {
                let other = SocketIdentity {
                    socket: test_socket(socket_dir.path(), &format!("non-owner-{i}.sock")),
                    ..identity.clone()
                };
                RecordingOwner::start_reporting_non_owner(other, project.path())
            })
            .collect();

        let out = super::doctor_scanning(
            project.path(),
            Examined::ProjectDir,
            &checkout_root(project.path()),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text;

        assert_eq!(
            out.lines()
                .find(|line| line.starts_with("server sees: "))
                .expect("a server-sees line is always printed"),
            format!(
                "server sees: no owner; checked {MAX_FOREIGN_CANDIDATES} other candidates \
                 and none named an owner; more may exist beyond the scan's limit"
            ),
            "with more stale candidates than the scan examines, it must not \
             claim the clean 'nothing is listening' it never established: {out}"
        );
    }

    /// A future forwarding proxy answers `Status` with `owner: false`; the
    /// scan must treat that exactly like no answer at all, not like an
    /// owner it can name.
    #[tokio::test]
    async fn test_doctor_ignores_a_reachable_socket_that_answers_it_is_not_the_owner() {
        let project = tempfile::tempdir().expect("a temp dir");
        let elsewhere = tempfile::tempdir().expect("a temp dir");

        let out = doctor_with_non_owner(project.path(), elsewhere.path()).await;

        assert_eq!(
            out.lines()
                .find(|line| line.starts_with("server sees: "))
                .expect("a server-sees line is always printed"),
            "server sees: no owner; nothing is listening on this project's socket",
            "{out}"
        );
    }

    /// A connection that was accepted and never answered means an owner
    /// exists and is merely busy, which must read differently from
    /// nobody being there at all: the reader's next step is "wait", not
    /// "start the host" or "go debug some other directory". Drives a
    /// real listener that really accepts the connection, not a mocked
    /// error, since that is the exact distinction at stake.
    #[tokio::test]
    async fn test_doctor_reports_a_busy_owner_rather_than_no_owner() {
        let project = tempfile::tempdir().expect("a temp dir");

        let out = doctor_with_busy_owner(project.path()).await;

        assert_eq!(
            out.lines()
                .find(|line| line.starts_with("server sees: "))
                .expect("a server-sees line is always printed"),
            format!(
                "server sees: a socket answered nothing within {}ms; an owner may be busy",
                SOCKET_TIMEOUT.as_millis()
            ),
            "{out}"
        );
        assert_eq!(
            out.lines()
                .find(|line| line.starts_with("backend pid: "))
                .expect("a backend pid line is always printed"),
            "backend pid: unknown",
            "a busy owner is an owner: it accepted the connection and then \
             did not say which process it is, which is not the same fact \
             as nothing holding the socket at all: {out}"
        );
    }

    /// A busy owner on this project's own socket must not trigger the
    /// foreign-owner scan at all, even when a real, related owner exists
    /// elsewhere: there is already an owner here, so there is nothing to
    /// look for. If the scan ran anyway, this would show the related
    /// owner's line instead of the busy line.
    #[tokio::test]
    async fn test_doctor_does_not_scan_for_a_foreign_owner_when_its_own_owner_is_busy() {
        let project = tempfile::tempdir().expect("a temp dir");
        let nested = project.path().join("nested");
        std::fs::create_dir(&nested).expect("mkdir");

        let out = doctor_with_busy_owner_and_related_owner(project.path(), &nested).await;

        assert_eq!(
            out.lines()
                .find(|line| line.starts_with("server sees: "))
                .expect("a server-sees line is always printed"),
            format!(
                "server sees: a socket answered nothing within {}ms; an owner may be busy",
                SOCKET_TIMEOUT.as_millis()
            ),
            "a busy owner on this project's own socket must not be reported \
             as no owner with some unrelated directory named as the cause: {out}"
        );
    }

    /// An owner that deliberately answers with an error has an
    /// explanation to give, and folding that into the busy line (as an
    /// earlier draft of this feature did) throws it away and replaces it
    /// with a guess about timing that the owner's prompt answer already
    /// disproves.
    #[tokio::test]
    async fn test_doctor_prints_an_owners_error_rather_than_calling_it_busy() {
        let project = tempfile::tempdir().expect("a temp dir");

        let out = doctor_with_owner_answering_error(project.path(), "boom").await;

        assert_eq!(
            out.lines()
                .find(|line| line.starts_with("server sees: "))
                .expect("a server-sees line is always printed"),
            "server sees: an owner answered with an error: boom",
            "{out}"
        );
    }

    /// A previous version's `Status` answer, missing a field this build
    /// now requires, is not the same fact as a busy owner: something
    /// answered at once, it just cannot be read. This is what a machine
    /// upgraded mid-session looks like from the doctor's side, and it is
    /// exactly when someone is likely to reach for this command.
    #[tokio::test]
    async fn test_doctor_reports_an_unreadable_reply_rather_than_calling_it_busy() {
        let project = tempfile::tempdir().expect("a temp dir");
        let raw = r#"{"op":"status","hash":"abc","socket":"x","pid":1,"owner":true,"root":"/x"}"#;

        let out = doctor_with_owner_answering_raw_status(project.path(), raw).await;

        let server_sees = out
            .lines()
            .find(|line| line.starts_with("server sees: "))
            .expect("a server-sees line is always printed");
        assert!(
            server_sees.contains("could not read its reply"),
            "an owner that answered promptly with something this build \
             cannot parse is not a busy owner: {out}"
        );
        assert!(
            !server_sees.contains("may be busy"),
            "calling a version mismatch 'busy' sends the reader looking \
             for load that does not exist: {out}"
        );
        assert!(
            !server_sees.contains("version"),
            "the four ways this exchange fails share only that something \
             holds the socket; naming one of them as the cause states \
             what the probe did not establish: {out}"
        );
        assert!(
            server_sees.contains("missing field"),
            "the error is the only thing on this line that tells a write \
             failure from a read failure from a hang-up from a parse \
             failure, which is the whole reason the prose is allowed to \
             stay silent about which one it was: {out}"
        );
    }

    /// The reason a scan failed is the whole difference between "could not
    /// scan" and the clean "nothing is listening", so it has to reach the
    /// line. The permission fixture below drives the same wording end to
    /// end but runs on Unix only, and the Windows pipe namespace cannot be
    /// made to fail from a test, so this is the wording's only coverage
    /// there.
    #[test]
    fn test_a_failed_scan_reports_its_reason_rather_than_a_clean_negative() {
        let line = super::no_owner_line(super::ForeignOwners::ScanFailed(
            "Access is denied. (os error 5)".to_string(),
        ));

        assert_eq!(
            line,
            "server sees: no owner for this directory; could not scan for other mcpls \
             instances: Access is denied. (os error 5)"
        );
    }

    /// A directory the scan cannot read (permissions, most plausibly) is
    /// not the same fact as an empty one: the scan never got to look, so
    /// it must say so rather than claiming the clean "nothing is
    /// listening" it has no evidence for. Unix-only: the permission trick
    /// this drives has no Windows equivalent, and the Windows pipe
    /// namespace's failure modes are not reproducible from a test.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_doctor_reports_a_scan_failure_rather_than_a_clean_no_owner() {
        use std::os::unix::fs::PermissionsExt;

        let project = tempfile::tempdir().expect("a temp dir");
        let socket_dir = tempfile::tempdir().expect("a temp dir");
        let identity = local_identity_for(project.path(), socket_dir.path());

        let original_mode = std::fs::metadata(socket_dir.path())
            .expect("stat the directory")
            .permissions()
            .mode();
        std::fs::set_permissions(socket_dir.path(), std::fs::Permissions::from_mode(0o000))
            .expect("lock the directory down");

        let inaccessible = std::fs::read_dir(socket_dir.path()).is_err();
        let out = super::doctor_scanning(
            project.path(),
            Examined::ProjectDir,
            &checkout_root(project.path()),
            &identity,
            &test_machine(socket_dir.path()),
            None,
        )
        .await
        .text;

        // Restore access before any assertion can panic and skip this,
        // leaving this test's own TempDir unable to clean itself up.
        std::fs::set_permissions(
            socket_dir.path(),
            std::fs::Permissions::from_mode(original_mode),
        )
        .expect("restore the directory's permissions");

        if !inaccessible {
            eprintln!("permission fixture unavailable: runner can read a mode-000 directory");
            return;
        }

        let server_sees = out
            .lines()
            .find(|line| line.starts_with("server sees: "))
            .expect("a server-sees line is always printed");
        assert!(
            server_sees.contains("could not scan"),
            "the scan never ran, so the doctor must say so rather than \
             report a clean negative it has no evidence for: {out}"
        );
        assert!(
            !server_sees.contains("nothing is listening"),
            "'I could not look' and 'I looked and found nothing' are \
             different facts: {out}"
        );
        assert!(
            server_sees.contains("Permission denied"),
            "the reason is why this state is distinguishable from a clean \
             negative at all; a bare 'could not scan' leaves the reader \
             with nothing to act on: {out}"
        );
    }

    #[tokio::test]
    async fn test_doctor_reports_whether_mcpls_is_on_path() {
        let project = tempfile::tempdir().expect("a temp dir");
        let (out, _identity) = doctor_with_nothing_running(project.path()).await;

        let line = out
            .lines()
            .find(|line| line.starts_with("mcpls on PATH: "))
            .expect(
                "hooks invoke mcpls from PATH, and a hook environment missing \
                 the install directory makes every hook do nothing, invisibly, \
                 so the doctor must carry one line that answers it",
            );
        let value = line
            .strip_prefix("mcpls on PATH: ")
            .expect("the line was found by this exact prefix above");
        assert!(
            value == "not found" || Path::new(value).is_absolute(),
            "the line has to carry an absolute path or a plain 'not found'; a \
             relative PATH entry (a bare 'bin', '.', or an empty ':: ' entry) \
             means nothing to whatever directory a hook later runs in: {line}"
        );
    }

    /// A path from `base` to `target`, built from `..` components and
    /// `target`'s own path past their common ancestor. Just enough to
    /// build a relative `PATH` entry for a test without mutating this
    /// process's actual current directory, which a multi-threaded test
    /// binary sharing one process cannot safely do.
    fn relative_from(base: &Path, target: &Path) -> PathBuf {
        let base: Vec<_> = base.components().collect();
        let target: Vec<_> = target.components().collect();
        let common = base
            .iter()
            .zip(target.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let mut relative = PathBuf::new();
        for _ in common..base.len() {
            relative.push("..");
        }
        for component in &target[common..] {
            relative.push(component.as_os_str());
        }
        relative
    }

    /// A non-executable `mcpls` is a broken install, not one a hook can run.
    /// Unix only: Windows decides executability by extension.
    #[cfg(unix)]
    #[test]
    fn test_resolve_on_path_skips_a_file_without_the_executable_bit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("a temp dir");
        let exe_path = dir.path().join("mcpls");
        std::fs::write(&exe_path, "").expect("write");
        std::fs::set_permissions(&exe_path, std::fs::Permissions::from_mode(0o644)).expect("chmod");

        let path_var = std::env::join_paths([dir.path()]).expect("join paths");

        assert_eq!(
            super::resolve_on_path(&path_var, "mcpls"),
            None,
            "a non-executable file by the right name is not something a \
             hook can run"
        );
    }

    /// A relative `PATH` entry means nothing to the directory a hook runs
    /// in. The entry is built relative to the real working directory so the
    /// test holds whatever the ambient `PATH` is.
    #[test]
    fn test_resolve_on_path_absolutizes_a_relative_path_entry() {
        let cwd = std::env::current_dir().expect("cwd");
        let dir = tempfile::tempdir_in(&cwd).expect("a temp dir on the same volume as cwd");
        let exe_name = if cfg!(windows) { "mcpls.exe" } else { "mcpls" };
        let exe_path = dir.path().join(exe_name);
        std::fs::write(&exe_path, "").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe_path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }

        let relative = relative_from(&cwd, dir.path());
        assert!(
            relative.is_relative(),
            "the point of this test is a PATH entry that is not already \
             absolute: {relative:?}"
        );
        let path_var = std::env::join_paths([relative]).expect("join paths");

        let found =
            super::resolve_on_path(&path_var, exe_name).expect("the executable is right there");
        assert!(
            found.is_absolute(),
            "a relative PATH entry must never reach the doctor's output \
             verbatim: {found:?}"
        );
    }

    #[test]
    fn test_doctor_without_identity_says_no_socket_could_exist_rather_than_no_owner() {
        let project = tempfile::tempdir().expect("a temp dir");
        let missing = project.path().join("does-not-exist");
        let error = mcpls_core::hooks::identity_for(&missing).expect_err("an unreachable dir");

        let out = super::doctor_without_identity(project.path(), Examined::ProjectDir, &error).text;

        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 7, "expected exactly seven lines: {out}");
        assert_eq!(lines[5], "watcher: unknown; no backend answered");
        assert!(
            lines[6].starts_with("problems: no socket can exist"),
            "a directory nothing can run in is a fault, not a clean bill: {out}"
        );
        assert_eq!(
            lines[0],
            format!("socket: none; could not derive an identity for this directory: {error}")
        );
        assert_eq!(
            lines[1],
            format!(
                "hook sees: {} (from CLAUDE_PROJECT_DIR) -> unknown",
                project.path().display()
            )
        );
        assert_eq!(
            lines[2], "server sees: nothing can run here; no socket exists to probe",
            "'unknown' on this line would be the second, contradictory sense \
             of the word one line above, where the hash genuinely cannot be \
             computed: {out}"
        );
        assert_eq!(
            lines[3], "backend pid: none",
            "every doctor state prints a backend pid line, even this one, so \
             the two commands' output has one consistent shape: {out}"
        );
        assert!(lines[4].starts_with("mcpls on PATH: "));
    }

    #[tokio::test]
    async fn test_codex_post_tool_use_reports_patched_files_under_the_subagent_session() {
        let recorder = RecordingOwner::start_with_flush(Some(DEFAULT_FLUSH_TEXT.to_string()));
        let cwd = recorder.project_dir().join("crates");
        let out = dispatch_as(
            Harness::Codex,
            &json!({
                "hook_event_name": "PostToolUse",
                "session_id": "s1",
                "agent_id": "a1",
                "cwd": cwd.display().to_string(),
                "tool_name": "apply_patch",
                "tool_input": {
                    "command": "*** Begin Patch\n*** Update File: src/a.rs\n*** End Patch\n"
                }
            }),
            &recorder,
        )
        .await;

        assert_eq!(out, flushed_context(HookEvent::PostToolUse));
        let requests = recorder.requests();
        let Request::Changed {
            session,
            paths,
            event,
            ..
        } = &requests[0]
        else {
            panic!("expected a changed request: {:?}", requests[0]);
        };
        assert_eq!(session.as_str(), "s1");
        assert_eq!(
            *paths,
            vec![cwd.join("src/a.rs")],
            "apply_patch paths are relative to the session's cwd"
        );
        assert_eq!(*event, ChangeEvent::Change);
        let Request::Flush { session, .. } = &requests[1] else {
            panic!("expected a flush request: {:?}", requests[1]);
        };
        assert_eq!(session.as_str(), "s1");
    }

    #[tokio::test]
    async fn test_codex_subagent_stop_keeps_the_subagent_session() {
        let recorder = RecordingOwner::start();
        let out = dispatch_as(
            Harness::Codex,
            &json!({ "hook_event_name": "SubagentStop", "session_id": "s1", "agent_id": "a1" }),
            &recorder,
        )
        .await;

        assert_eq!(out, "");
        assert_eq!(recorder.requests(), Vec::<Request>::new());
    }

    #[tokio::test]
    async fn test_hook_agent_identity_survives_changed_flush_and_ack() {
        for host in [Harness::ClaudeCode, Harness::Codex] {
            let recorder = RecordingOwner::start_with_flush(Some(DEFAULT_FLUSH_TEXT.to_string()));
            let payload = json!({
                "hook_event_name": if matches!(host, Harness::ClaudeCode) { "PostToolBatch" } else { "PostToolUse" },
                "session_id": "root/one",
                "agent_id": "child/two",
                "cwd": recorder.project_dir(),
                "tool_name": "apply_patch",
                "tool_calls": [{"tool_name": "Edit", "tool_input": {"file_path": "src/a.rs"}}],
                "tool_input": {"command": "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-old\n+new\n*** End Patch\n"}
            });
            dispatch_as(host, &payload, &recorder).await;
            let requests = recorder.requests();
            assert_eq!(requests.len(), 3);
            for request in requests {
                let wire = serde_json::to_value(request).unwrap();
                assert_eq!(wire["session"], "root/one");
                assert_eq!(wire["agent_id"], "child/two");
                assert_eq!(
                    wire["host"],
                    if matches!(host, Harness::ClaudeCode) {
                        "claude"
                    } else {
                        "codex"
                    }
                );
            }
        }
    }

    /// A Grok payload as Grok sends it: `camelCase` keys, with `snake_case`
    /// copies of the ones Claude Code also names.
    fn grok_payload(event: &str, session: &str, cwd: &Path, fields: &serde_json::Value) -> String {
        let mut payload = json!({
            "hookEventName": event, "hook_event_name": event,
            "sessionId": session, "session_id": session,
            "cwd": cwd, "workspaceRoot": cwd, "permissionMode": "default"
        });
        payload
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        payload.to_string()
    }

    async fn dispatch_grok(stdin: &str, recorder: &RecordingOwner) -> String {
        dispatch_named(
            Harness::Grok,
            stdin,
            recorder.project_dir(),
            Some(&recorder.identity),
        )
        .await
    }

    /// Dispatch a Grok payload run from the session's `main` checkout.
    async fn dispatch_grok_from_main(owners: &LinkedOwners, stdin: &str) -> String {
        dispatch_named(
            Harness::Grok,
            stdin,
            &owners.main,
            Some(&owners.session.identity),
        )
        .await
    }

    #[tokio::test]
    async fn test_grok_post_tool_use_reports_written_files_and_returns_their_diagnostics() {
        for tool in ["search_replace", "write"] {
            let recorder = RecordingOwner::start_with_flush(Some(DEFAULT_FLUSH_TEXT.to_string()));
            let cwd = recorder.project_dir().join("crates");
            let input = json!({"file_path": "src/a.rs", "old_string": "a", "new_string": "b"});
            let out = dispatch_grok(
                &grok_payload(
                    "PostToolUse",
                    "s1",
                    &cwd,
                    &json!({
                        "toolName": tool, "tool_name": tool, "toolUseId": "call_1",
                        "toolInput": input, "tool_input": input
                    }),
                ),
                &recorder,
            )
            .await;

            assert_eq!(out, flushed_context(HookEvent::PostToolUse), "{tool}");
            let requests = recorder.requests();
            let Request::Changed {
                session,
                paths,
                agent,
                ..
            } = &requests[0]
            else {
                panic!("expected a changed request: {:?}", requests[0]);
            };
            assert_eq!(session.as_str(), "s1");
            assert_eq!(agent.agent_id, None);
            assert_eq!(
                *paths,
                vec![cwd.join("src/a.rs")],
                "a relative file_path is written against the session's cwd"
            );
            let Request::Flush { session, .. } = &requests[1] else {
                panic!("expected a flush request: {:?}", requests[1]);
            };
            assert_eq!(session.as_str(), "s1");
        }
    }

    #[tokio::test]
    async fn test_grok_subagent_edit_flushes_under_its_own_session() {
        let recorder = RecordingOwner::start_with_flush(Some(DEFAULT_FLUSH_TEXT.to_string()));
        let path = recorder.project_dir().join("a.rs");
        let input = json!({"file_path": path});
        dispatch_grok(
            &grok_payload(
                "PostToolUse",
                "child",
                recorder.project_dir(),
                &json!({
                    "subagentType": "general", "toolName": "write", "tool_name": "write",
                    "toolInput": input, "tool_input": input
                }),
            ),
            &recorder,
        )
        .await;

        let requests = recorder.requests();
        assert_eq!(requests.len(), 3, "changed, flush, and its acknowledgement");
        for request in requests {
            let wire = serde_json::to_value(request).unwrap();
            assert_eq!(wire["session"], "child");
            assert_eq!(wire.get("agent_id"), None);
        }
    }

    #[tokio::test]
    async fn test_grok_user_prompt_submit_leaves_diagnostics_pending() {
        let recorder = RecordingOwner::start_with_flush(Some(DEFAULT_FLUSH_TEXT.to_string()));
        let out = dispatch_grok(
            &grok_payload(
                "UserPromptSubmit",
                "s1",
                recorder.project_dir(),
                &json!({"prompt": "hi"}),
            ),
            &recorder,
        )
        .await;

        assert_eq!(out, "");
        assert_eq!(
            recorder.requests(),
            Vec::<Request>::new(),
            "Grok discards a prompt hook's context, so a flush here would lose the diagnostics"
        );
    }

    #[tokio::test]
    async fn test_grok_session_end_ends_the_session() {
        let recorder = RecordingOwner::start();
        let out = dispatch_grok(
            &grok_payload(
                "SessionEnd",
                "s1",
                recorder.project_dir(),
                &json!({"reason": "shutdown"}),
            ),
            &recorder,
        )
        .await;

        assert_eq!(out, "");
        assert_eq!(
            recorder.requests(),
            vec![Request::EndSession {
                session: "s1".into()
            }]
        );
    }

    #[tokio::test]
    async fn test_a_grok_worktree_write_reaches_the_worktree_backend() {
        let flushing = |text: &str| OwnerBehavior {
            flush_text: Some(text.to_string()),
            ..OwnerBehavior::default()
        };
        let owners =
            start_linked_owners(flushing("main problem\n"), flushing("worktree problem\n"));
        let input = json!({
            "file_path": owners.wt.join("a.rs").display().to_string(),
            "content": "fn a() {}"
        });
        let out = dispatch_grok_from_main(
            &owners,
            &grok_payload(
                "PostToolUse",
                "s1",
                &owners.main,
                &json!({
                    "toolName": "write", "tool_name": "write", "toolUseId": "call_1",
                    "toolInput": input, "tool_input": input
                }),
            ),
        )
        .await;

        assert_eq!(
            owners.worktree.ops(),
            vec![
                "changed".to_string(),
                "flush".to_string(),
                "ack".to_string()
            ]
        );
        let worktree_requests = owners.worktree.requests();
        let Request::Changed {
            attributed, paths, ..
        } = &worktree_requests[0]
        else {
            panic!("expected a changed request: {:?}", worktree_requests[0]);
        };
        assert!(*attributed, "a Grok write is attributed to its agent");
        assert_eq!(*paths, vec![owners.wt.join("a.rs")]);
        assert!(
            changed_paths(&owners.session).is_empty(),
            "the session's backend must not receive the worktree path: {:?}",
            owners.session.requests()
        );
        assert!(out.contains("worktree problem"), "{out:?}");
    }

    #[test]
    fn test_grok_project_dir_is_the_payload_cwd() {
        assert_eq!(
            project_dir(
                Harness::Grok,
                &grok_payload("Stop", "s1", Path::new("/work/project"), &json!({}))
            ),
            PathBuf::from("/work/project")
        );
    }

    #[test]
    fn test_codex_project_dir_is_the_payload_cwd() {
        assert_eq!(
            project_dir(
                Harness::Codex,
                r#"{"hook_event_name":"Stop","cwd":"/work/project"}"#
            ),
            PathBuf::from("/work/project")
        );
        assert_eq!(
            project_dir(Harness::Codex, "not json"),
            PathBuf::from("."),
            "an unreadable payload falls back the way a missing CLAUDE_PROJECT_DIR does"
        );
    }

    /// An Antigravity payload as Antigravity sends it: camelCase keys, the
    /// workspace in `workspacePaths`, and no `cwd`.
    fn antigravity_payload(workspace: &Path, fields: &serde_json::Value) -> String {
        let mut payload = json!({
            "conversationId": "c1", "workspacePaths": [workspace],
            "modelName": "gemini-3.8-flash-low", "transcriptPath": "/tmp/transcript.jsonl"
        });
        payload
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        payload.to_string()
    }

    async fn dispatch_antigravity(
        event: HookEvent,
        stdin: &str,
        recorder: &RecordingOwner,
    ) -> String {
        super::dispatch_payload(
            Harness::Antigravity,
            event,
            stdin,
            recorder.project_dir(),
            Some(&recorder.identity),
        )
        .await
    }

    #[tokio::test]
    async fn test_antigravity_post_tool_use_reports_the_written_file_and_leaves_its_diagnostics_pending()
     {
        for (tool, key) in [
            ("write_to_file", "TargetFile"),
            ("replace_file_content", "TargetFile"),
            ("multi_replace_file_content", "TargetFile"),
            ("edit_file", "Path"),
            ("write_file", "Path"),
            ("create_file", "Path"),
        ] {
            let recorder = RecordingOwner::start();
            let path = recorder.project_dir().join("a.rs");
            let stdin = antigravity_payload(
                recorder.project_dir(),
                &json!({
                    "stepIdx": 2, "error": "",
                    "toolCall": {"name": tool, "args": {(key): path}}
                }),
            );
            let out = dispatch_antigravity(HookEvent::PostToolUse, &stdin, &recorder).await;

            assert_eq!(out, "", "Antigravity reads no context from PostToolUse");
            assert_eq!(
                recorder.requests(),
                vec![Request::Changed {
                    attributed: true,
                    agent: HookAgent {
                        agent_id: None,
                        host: HookHost::Codex,
                    },
                    session: "c1".into(),
                    paths: vec![path.clone()],
                    event: ChangeEvent::Change,
                }],
                "{tool}"
            );
        }
    }

    #[tokio::test]
    async fn test_antigravity_failed_write_reports_nothing() {
        let recorder = RecordingOwner::start();
        let path = recorder.project_dir().join("a.rs");
        let stdin = antigravity_payload(
            recorder.project_dir(),
            &json!({
                "stepIdx": 2, "error": "permission denied",
                "toolCall": {"name": "write_to_file", "args": {"TargetFile": path}}
            }),
        );
        let out = dispatch_antigravity(HookEvent::PostToolUse, &stdin, &recorder).await;

        assert_eq!(out, "", "a write that failed changed no file");
        assert_eq!(
            recorder.requests(),
            Vec::<Request>::new(),
            "a write that failed changed no file"
        );
    }

    #[tokio::test]
    async fn test_antigravity_pre_invocation_injects_the_flushed_diagnostics() {
        let recorder = RecordingOwner::start();
        let stdin = antigravity_payload(
            recorder.project_dir(),
            &json!({"invocationNum": 1, "initialNumSteps": 1}),
        );
        let out = dispatch_antigravity(HookEvent::PreInvocation, &stdin, &recorder).await;

        assert_eq!(
            out,
            json!({"injectSteps": [{"systemMessage": {"systemMessage": DEFAULT_FLUSH_TEXT}}]})
                .to_string()
        );
        assert!(
            recorder
                .requests()
                .iter()
                .any(|r| matches!(r, Request::Flush { session, .. } if session == "c1")),
            "the flush names the conversation"
        );
    }

    #[tokio::test]
    async fn test_antigravity_pre_invocation_with_nothing_to_report_answers_nothing() {
        let recorder = RecordingOwner::start_with_flush(None);
        let stdin = antigravity_payload(
            recorder.project_dir(),
            &json!({"invocationNum": 1, "initialNumSteps": 1}),
        );
        let out = dispatch_antigravity(HookEvent::PreInvocation, &stdin, &recorder).await;

        assert_eq!(out, "");
    }

    #[test]
    fn test_antigravity_project_dir_is_the_first_workspace_path() {
        assert_eq!(
            project_dir(
                Harness::Antigravity,
                &antigravity_payload(Path::new("/work/project"), &json!({}))
            ),
            PathBuf::from("/work/project")
        );
        assert_eq!(
            project_dir(Harness::Antigravity, "not json"),
            PathBuf::from(".")
        );
    }
}
