//! Dispatching one Antigravity hook invocation.
//!
//! Antigravity reads no context from `PostToolUse`, and it reads injected steps
//! from `PreInvocation`, which runs before each model call. So an edit's hook
//! only reports the file it wrote, and the next model call flushes the
//! diagnostics that edit caused.
//!
//! File events and flushes reach the backend of each file's checkout, as Claude Code's do.

use std::path::{Path, PathBuf};

use anyhow::Result;
use mcpls_core::bridge::HookHost;
use mcpls_core::hooks::{ChangeEvent, Request, SocketIdentity, send};
use pabal::{Antigravity, AntigravityView, Fields, Payload, Tool};

use super::{
    Changes, HookEvent, SOCKET_TIMEOUT, backends_for, flush_backends, session_and_agent,
    written_paths,
};

/// The files a call wrote. pabal 0.4 knows Antigravity's `write_to_file`
/// family, and this adds the `edit_file`, `write_file` and `create_file`
/// tools that name the file in `Path`.
fn written(tool: Option<Tool<'_>>) -> Vec<PathBuf> {
    match tool {
        Some(Tool::Other {
            name: "edit_file" | "write_file" | "create_file",
            input,
        }) => input["Path"]
            .as_str()
            .map(PathBuf::from)
            .into_iter()
            .collect(),
        tool => written_paths(tool),
    }
}

pub(super) async fn run(
    event: HookEvent,
    stdin: &str,
    project_dir: &Path,
    identity: Option<&SocketIdentity>,
) -> Result<String> {
    let payload = Payload::<Antigravity>::parse_named(event.wire_name(), stdin)?;
    let Some(identity) = identity else {
        return Ok(String::new());
    };
    // The wire has no Antigravity host, which keeps older backends reading it.
    let (session, agent) = session_and_agent(&payload, HookHost::Codex);

    match payload.view() {
        AntigravityView::PostToolUse(post) => {
            // A failed call changed no file.
            if post.raw()["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty())
            {
                return Ok(String::new());
            }
            let paths = written(post.tool());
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
            Ok(String::new())
        }

        AntigravityView::PreInvocation(_) => {
            let backends = backends_for(project_dir, identity, Vec::new());
            let context = flush_backends(backends, agent, session, Changes::None).await;
            // pabal offers no answer for `PreInvocation`, so this writes the
            // injected step that its `SessionStart` answer also writes.
            Ok(context.map_or_else(String::new, |text| {
                serde_json::json!({"injectSteps": [{"systemMessage": {"systemMessage": text}}]})
                    .to_string()
            }))
        }

        _ => Ok(String::new()),
    }
}
