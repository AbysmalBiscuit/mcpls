//! Dispatching one Antigravity hook invocation.
//!
//! Antigravity reads no context from `PostToolUse`, and it reads injected steps
//! from `PreInvocation`, which runs before each model call. So an edit's hook
//! only reports the file it wrote, and the next model call flushes the
//! diagnostics that edit caused.
//!
//! File events and flushes reach the backend of each file's checkout, as Claude Code's do.

use std::path::Path;

use anyhow::Result;
use mcpls_core::bridge::HookHost;
use mcpls_core::hooks::{ChangeEvent, Request, SocketIdentity, send};
use pabal::{Antigravity, AntigravityView, Fields, Payload, Response as HookOutput};

use super::{
    Changes, HookEvent, SOCKET_TIMEOUT, backends_for, context_output, flush_backends,
    session_and_agent, written_paths,
};

pub(super) async fn run(
    event: HookEvent,
    stdin: &str,
    project_dir: &Path,
    identity: Option<&SocketIdentity>,
) -> Result<HookOutput> {
    let payload = Payload::<Antigravity>::parse_named(event.wire_name(), stdin)?;
    let Some(identity) = identity else {
        return Ok(HookOutput::none());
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
                return Ok(HookOutput::none());
            }
            let paths = written_paths(post.tool());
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

        AntigravityView::PreInvocation(invocation) => {
            let backends = backends_for(project_dir, identity, Vec::new());
            let context = flush_backends(backends, agent, session, Changes::None).await;
            Ok(context_output(&invocation, context))
        }

        _ => Ok(HookOutput::none()),
    }
}
