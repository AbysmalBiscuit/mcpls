//! The plugin's manifests are JSON that other programs read, so these check
//! the invariants that break without an error: the version every manifest
//! pins, the `PATH` lookup every entry runs, and the manifest file Codex must
//! never find.

#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn json(relative: &str) -> Value {
    let path = repo_root().join(relative);
    let text = fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// A schema-bearing `plugin.json` at the plugin root switches Codex to the
/// Agent Plugins format, which starts the MCP server inside the plugin
/// directory and loads no hooks at all.
#[test]
fn test_the_plugin_root_has_no_plugin_json() {
    assert!(!repo_root().join("plugin/plugin.json").exists());
}

/// The bootstrap installs the release named by the Claude Code manifest's
/// version, so every file repeating that version must agree with the
/// workspace the release is built from.
#[test]
fn test_every_manifest_pins_the_workspace_version() {
    let cargo: toml::Table = fs::read_to_string(repo_root().join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let workspace = cargo["workspace"]["package"]["version"].as_str().unwrap();

    let pinned = [
        (
            "plugin/.claude-plugin/plugin.json",
            json("plugin/.claude-plugin/plugin.json")["version"].clone(),
        ),
        (
            "plugin/.codex-plugin/plugin.json",
            json("plugin/.codex-plugin/plugin.json")["version"].clone(),
        ),
        (
            "plugin/.grok-plugin/plugin.json",
            json("plugin/.grok-plugin/plugin.json")["version"].clone(),
        ),
        (
            "plugin/.antigravity-plugin/plugin.json",
            json("plugin/.antigravity-plugin/plugin.json")["version"].clone(),
        ),
        (
            ".claude-plugin/marketplace.json",
            json(".claude-plugin/marketplace.json")["plugins"][0]["version"].clone(),
        ),
    ];
    for (file, version) in pinned {
        assert_eq!(version.as_str(), Some(workspace), "{file}");
    }
}

/// Every entry a harness runs names `mcpls` on `PATH`, which the bootstrap
/// installs at session start, and each harness's hook file names only events
/// that harness has.
#[test]
fn test_every_entry_runs_mcpls_from_path() {
    assert_eq!(
        json("plugin/.mcp.json")["mcpServers"]["mcpls"],
        serde_json::json!({ "command": "mcpls" })
    );

    let codex = json("plugin/.codex-plugin/plugin.json");
    assert_eq!(codex["hooks"], "./hooks/hooks-codex.json");
    assert_eq!(
        codex["mcpServers"], "./.mcp.json",
        "an inline object would replace the shared registration"
    );

    // Grok ignores what a SessionStart hook prints, so it has no brief.
    let harnesses: [HookFile; 3] = [
        (
            "plugin/hooks/hooks.json",
            "claude-code",
            Some("mcpls brief"),
            "\"${CLAUDE_PLUGIN_ROOT}/hooks/run-hook.cmd\" bootstrap-binaries claude-code",
            &[
                "PostToolBatch",
                "PostToolUse",
                "SessionEnd",
                "SessionStart",
                "UserPromptSubmit",
            ],
        ),
        (
            "plugin/hooks/hooks-codex.json",
            "codex",
            Some("mcpls brief --additional-context"),
            "\"${PLUGIN_ROOT}/hooks/run-hook.cmd\" bootstrap-binaries codex",
            &[
                "PostToolUse",
                "SessionEnd",
                "SessionStart",
                "UserPromptSubmit",
            ],
        ),
        (
            "plugin/hooks/hooks-grok.json",
            "grok",
            None,
            "\"$GROK_PLUGIN_ROOT/hooks/run-hook.cmd\" bootstrap-binaries grok",
            &["PostToolUse", "SessionEnd", "SessionStart"],
        ),
    ];
    for (file, harness, brief, bootstrap, events) in harnesses {
        let hooks = json(file);
        let hooks = hooks["hooks"].as_object().unwrap();
        let mut names: Vec<&str> = hooks.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, events, "{file}");

        let mut bootstraps = Vec::new();
        let mut briefs = Vec::new();
        for (event, groups) in hooks {
            let groups = groups.as_array().unwrap();
            assert!(!groups.is_empty(), "{file}: {event}");
            for group in groups {
                let registrations = group["hooks"].as_array().unwrap();
                assert!(!registrations.is_empty(), "{file}: {event}");
                for registration in registrations {
                    assert_eq!(registration["type"], "command", "{file}: {event}");
                    if registration["command"] == bootstrap {
                        bootstraps.push(event.as_str());
                    } else if brief.is_some_and(|brief| registration["command"] == brief) {
                        briefs.push(event.as_str());
                    } else {
                        assert_eq!(
                            registration["command"],
                            format!("mcpls hook {} --harness {harness}", kebab(event)),
                            "{file}: {event}"
                        );
                    }
                }
            }
        }
        assert_eq!(
            bootstraps,
            ["SessionStart"],
            "{file}: the bootstrap runs once, at session start"
        );
        assert_eq!(
            briefs,
            brief.map_or(vec![], |_| vec!["SessionStart"]),
            "{file}: the brief runs once, at session start"
        );
    }

    assert_eq!(
        json("plugin/hooks/hooks-codex.json")["hooks"]["SessionStart"][0]["hooks"][0]["commandWindows"],
        "& \"${PLUGIN_ROOT}/hooks/run-hook.cmd\" bootstrap-binaries codex",
        "Codex runs Windows hooks through PowerShell, where a quoted path needs the call operator"
    );
}

/// A hook file: its path, the `--harness` its entries pass, its brief
/// command if it has one, its bootstrap command, and the events it names.
type HookFile = (
    &'static str,
    &'static str,
    Option<&'static str>,
    &'static str,
    &'static [&'static str],
);

/// Grok finds `.grok-plugin/plugin.json` before the Claude Code manifest,
/// and its `hooks` path replaces the default `hooks/hooks.json`.
#[test]
fn test_grok_reads_its_own_hook_file() {
    assert_eq!(
        json("plugin/.grok-plugin/plugin.json")["hooks"],
        "./hooks/hooks-grok.json",
        "without it Grok runs hooks/hooks.json, Claude Code's file"
    );
    // Grok writes a braced `${GROK_PLUGIN_ROOT}` into the command at load
    // time, which leaves PowerShell a bare quoted path. Left unbraced, the
    // variable survives to spawn, where Grok adds the call operator itself.
    assert!(
        !json("plugin/hooks/hooks-grok.json")
            .to_string()
            .contains("${"),
        "Grok runs Windows hooks through PowerShell, where a quoted path needs the call operator"
    );
}

/// Antigravity reads `hooks.json` and `mcp_config.json` only from the plugin
/// root, and runs each plugin hook from that root.
#[test]
fn test_antigravity_reads_its_hooks_and_servers_from_the_plugin_root() {
    assert_eq!(
        json("plugin/mcp_config.json")["mcpServers"]["mcpls"],
        serde_json::json!({ "command": "mcpls" })
    );

    let hooks = json("plugin/hooks.json");
    let roots: Vec<&str> = hooks
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(roots, ["mcpls"]);

    let group = &hooks["mcpls"];
    let mut events: Vec<&str> = group
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    events.sort_unstable();
    assert_eq!(events, ["PostToolUse", "PreInvocation", "SessionStart"]);

    assert_eq!(
        group["SessionStart"],
        serde_json::json!([{ "command": "./hooks/run-hook.cmd bootstrap-binaries antigravity", "timeout": 300 }]),
        "the bootstrap runs from the plugin root, which is the hook's working directory"
    );
    assert_eq!(
        group["PostToolUse"][0]["matcher"],
        "edit_file|write_file|create_file|write_to_file|replace_file_content|multi_replace_file_content"
    );
    assert_eq!(
        group["PostToolUse"][0]["hooks"],
        serde_json::json!([{ "command": "mcpls hook post-tool-use --harness antigravity" }])
    );
    assert_eq!(
        group["PreInvocation"],
        serde_json::json!([{ "command": format!("mcpls hook {} --harness antigravity", kebab("PreInvocation")) }])
    );
}

/// The verb a harness event registers under: `PostToolUse` is
/// `post-tool-use`, the spelling devkit's hook verbs use too.
fn kebab(event: &str) -> String {
    let mut verb = String::new();
    for c in event.chars() {
        if c.is_ascii_uppercase() && !verb.is_empty() {
            verb.push('-');
        }
        verb.push(c.to_ascii_lowercase());
    }
    verb
}
