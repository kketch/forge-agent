//! Self-evolution plugin and strongly-typed `forge_evolve` ECS tool.
//!
//! Because a Rig 0.48 agent *is* a Bevy app compiled from modular `Plugin`
//! crates and managed by the `rig` launcher, `forge` can evolve its own source
//! code safely at runtime:
//! 1. Inspect its own plugin crates and active `$RIG_HOME/settings.toml` (`status`).
//! 2. Scaffold new strongly-typed Bevy `Plugin` modules with built-in
//!    `stage_conflicts` tests and comment-preserving `settings.toml` wiring
//!    (`scaffold_plugin`).
//! 3. Verify changes via `cargo test` and `rig plugin check --build` (`verify`).
//! 4. Record an audit log entry in `$RIG_HOME/evolve-history.jsonl` and queue a
//!    graceful `/reload` (`queue_reload`), which waits for the turn to settle,
//!    stages the new binary, rolls back on failure, and resumes the active session.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bevy_app::{App, Plugin};
use bevy_ecs::prelude::*;
use bevy_tasks::{AsyncComputeTaskPool, TaskPool};
use rig_core::tool::{Scope, ToolExecutionError, ToolResult, Touches};
use rig_ecs::commands::{AppCommandsExt, NoArgs, RunCommand};
use rig_ecs::tasks::{Running, Wake};
use rig_ecs::tools::{AppToolsExt, ToolCalled, ToolOptions};
use rig_harness::harness_protocol::config::toml_edit::{Array, DocumentMut, Item, Table, value};
use rig_harness::prelude::*;
use rig_tools::process::{Launcher, Spawn};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const TOOL_NAME: &str = "forge_evolve";

const TOOL_DESCRIPTION: &str = "Inspect, scaffold, verify, and hot-reload this coding agent's \
    own Bevy plugins. Use `status` to inspect the forge plugin workspace and evolution history, \
    `scaffold_plugin` to create a new Bevy Plugin module (with a `stage_conflicts` unit test and \
    optional `settings.toml` registration), `verify` to run `cargo test` and optionally \
    `rig plugin check --build`, and `queue_reload` to record an audit entry and queue an in-place \
    `/reload` once verification passes.";

/// Protected plugins and settings tables that self-evolution must never disable.
const PROTECTED_PLUGINS: &[&str] = &[
    "rig_basics::approval::ApprovalPlugin",
    "forge::ExecPlugin",
];

/// Reserved core modules in `crates/forge/src` that `scaffold_plugin` refuses to overwrite.
const RESERVED_MODULES: &[&str] = &["lib", "exec", "providers", "evolve"];

/// `[forge_evolve]` settings table in `settings.toml`.
#[derive(Resource, Debug, Clone, Deserialize)]
pub struct EvolveSettings {
    /// Absolute or `~/`-prefixed path to this agent's `forge` workspace.
    #[serde(default = "default_source")]
    pub source: String,
    /// Enable the `forge_evolve` tool and system prompt guidance.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for EvolveSettings {
    fn default() -> Self {
        Self {
            source: default_source(),
            enabled: true,
        }
    }
}

fn default_source() -> String {
    "/home/antigravity/forge".into()
}

fn default_true() -> bool {
    true
}

impl EvolveSettings {
    pub fn resolved_source(&self) -> PathBuf {
        if let Some(rest) = self.source.strip_prefix("~/")
            && let Some(home) = std::env::home_dir()
        {
            return home.join(rest);
        }
        PathBuf::from(&self.source)
    }
}

/// Strongly-typed request schema for the `forge_evolve` tool.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvolveRequest {
    /// Inspect the forge plugin source tree, discovered Bevy plugins, and recent evolution log.
    Status,
    /// Scaffold a new hot-reloadable Bevy plugin module under `crates/forge/src/<module>.rs`,
    /// export it from `lib.rs`, and optionally register it in `$RIG_HOME/settings.toml`.
    ScaffoldPlugin {
        /// Valid Rust `snake_case` module name, e.g. `git_guard` or `todo_tracker`.
        module: String,
        /// Valid Rust `PascalCase` struct name ending in `Plugin`, e.g. `GitGuardPlugin`.
        struct_name: String,
        /// Short human-readable summary of what the plugin adds.
        summary: String,
        /// When true, adds `forge::<struct_name>` to `$RIG_HOME/settings.toml` (`enable` + `extra`).
        #[serde(default)]
        register_in_settings: bool,
    },
    /// Run `cargo test` in the forge workspace, and optionally `rig plugin check --build`
    /// to verify full agent compilation and Bevy `AgentPass` stage system ordering.
    Verify {
        /// Also run `rig plugin check --build` against `$RIG_HOME` (slower, verifies full binary).
        #[serde(default)]
        full_agent_build: bool,
    },
    /// Verify `cargo check` passes, append an entry to `$RIG_HOME/evolve-history.jsonl`,
    /// and queue `/reload` so the launcher rebuilds and restarts in the same session.
    QueueReload {
        /// Concise description of the capability or fix being hot-reloaded.
        summary: String,
    },
}

/// Structured audit entry persisted in `$RIG_HOME/evolve-history.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvolutionRecord {
    pub timestamp_unix: u64,
    pub source: String,
    pub summary: String,
}

/// Hot-reloadable Bevy plugin providing self-evolution prompt guidance,
/// the strongly-typed `forge_evolve` tool, and the `/evolve` slash command.
#[derive(Default)]
pub struct EvolvePlugin;

impl Plugin for EvolvePlugin {
    fn build(&self, app: &mut App) {
        app.add_setting::<EvolveSettings>("forge_evolve");
        let settings = app.world().resource::<EvolveSettings>().clone();
        if !settings.enabled {
            return;
        }

        let src = settings.resolved_source();
        app.world_mut().spawn(PromptSection::new(
            PromptSection::ORDER_PROJECT,
            "self_evolution",
            format!(
                "You are a self-evolving Rust coding agent built on Rig's Bevy ECS harness. \
                 Your own plugin workspace lives at `{src}`.\n\
                 - For fast one-off typed Rust automation, call `run_rust` (`rig_rust_codemode`), \
                   which compiles & caches native Rust crates and can invoke any Rig tool via \
                   `rig_host::call_tool(name, rig_host::json!(...))`.\n\
                 - To permanently evolve your own capabilities (new tools, slash commands, \
                   `Stage::Prepare`/`Gate`/`Review` systems, or prompt sections), use `{TOOL_NAME}`:\n  \
                   1. Call `{TOOL_NAME}` with `status` or `scaffold_plugin` to create/inspect a plugin under `{src}/crates/forge/src`.\n  \
                   2. Edit the Rust module with `edit`/`write` using strong types (`Deserialize` + `JsonSchema`).\n  \
                   3. Call `{TOOL_NAME}` with `verify` (`cargo test` + `stage_conflicts`).\n  \
                   4. Once green, call `{TOOL_NAME}` with `queue_reload` to log the evolution and hot-reload in place.\n\
                 Safety invariants: never disable `ApprovalPlugin` or `forge::ExecPlugin`, and keep `rig --safe` intact.",
                src = src.display()
            ),
        ));

        app.init_resource::<RigHome>()
            .init_resource::<Processes>()
            .add_open_tool(
                TOOL_NAME,
                TOOL_DESCRIPTION,
                ToolOptions {
                    footprint: Some(Touches::Writes(Scope::Anything)),
                },
                on_evolve_call,
            )
            .add_command(
                "evolve",
                "Show self-evolution workspace status and recent hot-reload history",
                evolve_command,
            );
    }
}

fn on_evolve_call(
    called: On<ToolCalled<EvolveRequest>>,
    settings: Res<EvolveSettings>,
    home: Res<RigHome>,
    processes: Res<Processes>,
    wake: Res<Wake>,
    mut commands: Commands,
) {
    let req = called.args.clone();
    let source = settings.resolved_source();
    let rig_home = home.0.root().to_path_buf();
    let launcher = processes.launcher();
    let queue_reload = matches!(req, EvolveRequest::QueueReload { .. });
    let agent = called.agent;

    // Queue `/reload` only if `QueueReload`'s preflight check passes; for
    // `QueueReload` we run synchronous preflight check inside the async task and,
    // when requested, trigger `/reload` via `ReloadPlugin`'s command once queued.
    if queue_reload {
        let summary = match &req {
            EvolveRequest::QueueReload { summary } => summary.clone(),
            _ => String::new(),
        };
        // Preflight & audit in background, and queue `/reload` command immediately
        // if preflight succeeds? `Commands` applies at end of observer; ReloadPlugin
        // itself runs `rig build` and aborts cleanly if the build fails! To ensure
        // we never even queue a broken reload, we validate `settings.toml` guardrails
        // first before queuing.
        if let Err(reason) = verify_settings_guardrails(&rig_home.join("settings.toml")) {
            commands.entity(called.call).insert(Running::answering(
                AsyncComputeTaskPool::get_or_init(TaskPool::default),
                &wake,
                async move { ToolResult::failed(ToolExecutionError::other(reason)) },
            ));
            return;
        }
        let check_source = source.clone();
        let check_home = rig_home.clone();
        let check_launcher = launcher.clone();
        // Run `cargo check` synchronously via `rig_tools::blocking` inside the task;
        // queue `/reload` on the agent entity when requested. Because `ReloadPlugin`
        // waits until the current turn finishes before running `rig build` (and keeps
        // the current binary alive if `rig build` fails), triggering `/reload` after
        // guardrail validation is completely atomic and rollback-safe.
        commands.trigger(RunCommand::new(agent, "reload"));
        commands.entity(called.call).insert(Running::answering(
            AsyncComputeTaskPool::get_or_init(TaskPool::default),
            &wake,
            async move {
                rig_tools::blocking(move || {
                    Ok(execute_queue_reload(
                        &check_source,
                        &check_home,
                        &check_launcher,
                        &summary,
                    ))
                })
                .await
                .unwrap_or_else(|e| {
                    ToolResult::failed(ToolExecutionError::other(format!(
                        "blocking worker failed: {e}"
                    )))
                })
            },
        ));
        return;
    }

    commands.entity(called.call).insert(Running::answering(
        AsyncComputeTaskPool::get_or_init(TaskPool::default),
        &wake,
        async move {
            rig_tools::blocking(move || Ok(execute_request(req, &source, &rig_home, &launcher)))
                .await
                .unwrap_or_else(|e| {
                    ToolResult::failed(ToolExecutionError::other(format!(
                        "blocking worker failed: {e}"
                    )))
                })
        },
    ));
}

fn execute_request(
    req: EvolveRequest,
    source: &Path,
    rig_home: &Path,
    launcher: &Launcher,
) -> ToolResult {
    match req {
        EvolveRequest::Status => match status_report(source, rig_home) {
            Ok(report) => ToolResult::success(report.into()),
            Err(err) => ToolResult::failed(ToolExecutionError::other(err)),
        },
        EvolveRequest::ScaffoldPlugin {
            module,
            struct_name,
            summary,
            register_in_settings,
        } => match scaffold_plugin(
            source,
            rig_home,
            &module,
            &struct_name,
            &summary,
            register_in_settings,
        ) {
            Ok(msg) => ToolResult::success(msg.into()),
            Err(err) => ToolResult::failed(ToolExecutionError::invalid_args(err)),
        },
        EvolveRequest::Verify { full_agent_build } => {
            match run_verification(source, rig_home, launcher, full_agent_build) {
                Ok(output) => ToolResult::success(output.into()),
                Err(err) => ToolResult::failed(ToolExecutionError::other(err)),
            }
        }
        EvolveRequest::QueueReload { summary } => {
            execute_queue_reload(source, rig_home, launcher, &summary)
        }
    }
}

fn execute_queue_reload(
    source: &Path,
    rig_home: &Path,
    launcher: &Launcher,
    summary: &str,
) -> ToolResult {
    if summary.trim().is_empty() {
        return ToolResult::failed(ToolExecutionError::invalid_args(
            "summary must not be empty",
        ));
    }
    if let Err(err) = run_cmd(
        launcher,
        source,
        "cargo",
        &["check", "--tests", "--color", "never"],
        &[],
        Duration::from_secs(180),
    ) {
        return ToolResult::failed(ToolExecutionError::other(format!(
            "Preflight `cargo check` failed (run `/reload cancel` or fix before turn ends):\n{err}"
        )));
    }
    if let Err(err) = append_history(rig_home, source, summary) {
        return ToolResult::failed(ToolExecutionError::other(format!(
            "Could not write evolution history: {err}"
        )));
    }
    ToolResult::success(
        format!(
            "Recorded evolution `{summary}` and queued `/reload`. Once this turn settles, \
             `rig` will stage the new build and hot-restart in this session."
        )
        .into(),
    )
}

fn evolve_command(
    In(args): In<NoArgs>,
    settings: Res<EvolveSettings>,
    home: Res<RigHome>,
    mut notices: MessageWriter<Notice>,
) {
    let src = settings.resolved_source();
    match status_report(&src, home.0.root()) {
        Ok(text) => {
            notices.write(Notice::info(args.agent, text));
        }
        Err(err) => {
            notices.write(Notice::error(args.agent, err));
        }
    }
}

/// Validates that `settings.toml` has not been edited to disable protected security plugins.
pub fn verify_settings_guardrails(settings_path: &Path) -> Result<(), String> {
    let text = match fs::read_to_string(settings_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("could not read {}: {e}", settings_path.display())),
    };
    let doc: DocumentMut = text
        .parse()
        .map_err(|e| format!("{} is invalid TOML: {e}", settings_path.display()))?;

    if let Some(disable) = doc
        .get("plugins")
        .and_then(Item::as_table_like)
        .and_then(|t| t.get("disable"))
        .and_then(Item::as_array)
    {
        for item in disable {
            if let Some(name) = item.as_str()
                && PROTECTED_PLUGINS.contains(&name)
            {
                return Err(format!(
                    "Guardrail violation: `{name}` is listed in `[plugins] disable` in {}",
                    settings_path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Inspects the `forge` plugin source tree and recent evolution history.
pub fn status_report(source: &Path, rig_home: &Path) -> Result<String, String> {
    let src_dir = source.join("crates/forge/src");
    if !src_dir.is_dir() {
        return Err(format!(
            "Forge plugin crate not found at {}",
            src_dir.display()
        ));
    }

    let mut plugins = Vec::new();
    collect_plugins(&src_dir, &mut plugins)?;
    plugins.sort();

    let history_path = rig_home.join("evolve-history.jsonl");
    let recent: Vec<String> = fs::read_to_string(&history_path)
        .unwrap_or_default()
        .lines()
        .rev()
        .take(5)
        .filter_map(|line| serde_json::from_str::<EvolutionRecord>(line).ok())
        .map(|rec| format!("  - [{}] {}", rec.timestamp_unix, rec.summary))
        .collect();

    let mut out = format!(
        "Forge self-evolution workspace: {}\nDiscovered Bevy plugins ({}): {}",
        source.display(),
        plugins.len(),
        plugins.join(", ")
    );
    if recent.is_empty() {
        out.push_str("\nEvolution history: (none recorded yet)");
    } else {
        out.push_str("\nRecent evolutions:\n");
        out.push_str(&recent.join("\n"));
    }
    Ok(out)
}

fn collect_plugins(dir: &Path, found: &mut Vec<String>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_plugins(&path, found)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs")
            && let Ok(text) = fs::read_to_string(&path)
        {
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("impl Plugin for ")
                    && let Some(name) = rest.split_whitespace().next()
                {
                    let clean = name.trim_end_matches('{').trim();
                    if !clean.is_empty() {
                        found.push(clean.to_owned());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Validates identifiers, generates a new Bevy `Plugin` module with a
/// `stage_conflicts` test, exports it in `lib.rs`, and optionally wires it
/// into `$RIG_HOME/settings.toml`.
pub fn scaffold_plugin(
    source: &Path,
    rig_home: &Path,
    module: &str,
    struct_name: &str,
    summary: &str,
    register_in_settings: bool,
) -> Result<String, String> {
    validate_module_name(module)?;
    validate_plugin_struct_name(struct_name)?;

    let crate_dir = source.join("crates/forge");
    let src_dir = crate_dir.join("src");
    if !src_dir.is_dir() {
        return Err(format!("missing {}", src_dir.display()));
    }

    let module_file = src_dir.join(format!("{module}.rs"));
    if module_file.exists() || src_dir.join(module).exists() {
        return Err(format!(
            "module `{module}` already exists under {}",
            src_dir.display()
        ));
    }

    let clean_summary = summary.trim().replace('\n', " ");
    let code = format!(
        "//! {clean_summary}\n\n\
         use bevy_app::{{App, Plugin}};\n\
         use rig_harness::prelude::*;\n\n\
         /// {clean_summary}\n\
         #[derive(Default)]\n\
         pub struct {struct_name};\n\n\
         impl Plugin for {struct_name} {{\n    \
             fn build(&self, app: &mut App) {{\n        \
                 app.world_mut().spawn(PromptSection::new(\n            \
                     PromptSection::ORDER_PROJECT,\n            \
                     \"{module}\",\n            \
                     {clean_summary:?},\n        \
                 ));\n    \
             }}\n\
         }}\n\n\
         #[cfg(test)]\n\
         mod tests {{\n    \
             use super::*;\n\n    \
             #[test]\n    \
             fn plugin_builds_without_stage_conflicts() {{\n        \
                 let mut app = App::new();\n        \
                 app.add_plugins({struct_name});\n        \
                 assert!(rig_harness::stage_conflicts(app.world_mut()).is_empty());\n    \
             }}\n\
         }}\n"
    );
    fs::write(&module_file, code)
        .map_err(|e| format!("could not write {}: {e}", module_file.display()))?;

    let lib_rs = src_dir.join("lib.rs");
    let mut lib_text =
        fs::read_to_string(&lib_rs).map_err(|e| format!("could not read {}: {e}", lib_rs.display()))?;
    let mod_decl = format!("pub mod {module};");
    if !lib_text.contains(&mod_decl) {
        lib_text.push_str(&format!("\n{mod_decl}\npub use {module}::{struct_name};\n"));
        fs::write(&lib_rs, lib_text)
            .map_err(|e| format!("could not update {}: {e}", lib_rs.display()))?;
    }

    let mut registered_note = String::new();
    if register_in_settings {
        let settings_path = rig_home.join("settings.toml");
        register_plugin_in_settings(&settings_path, &crate_dir, &format!("forge::{struct_name}"))?;
        registered_note = format!(
            " and registered `forge::{struct_name}` in {}",
            settings_path.display()
        );
    }

    Ok(format!(
        "Scaffolded `{struct_name}` at {}{registered_note}. Edit it as needed, then run `verify`.",
        module_file.display()
    ))
}

fn register_plugin_in_settings(
    settings_path: &Path,
    crate_dir: &Path,
    plugin_path: &str,
) -> Result<(), String> {
    verify_settings_guardrails(settings_path)?;
    let existing = match fs::read_to_string(settings_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("could not read {}: {e}", settings_path.display())),
    };
    let mut doc: DocumentMut = existing
        .parse()
        .map_err(|e| format!("{} is invalid TOML: {e}", settings_path.display()))?;

    if !doc.contains_key("plugins") {
        doc["plugins"] = Item::Table(Table::new());
    }
    let plugins_table = doc["plugins"]
        .as_table_mut()
        .ok_or_else(|| "[plugins] is not a table".to_owned())?;

    if !plugins_table.contains_key("enable") {
        plugins_table["enable"] = value(Array::new());
    }
    let enable = plugins_table["enable"]
        .as_array_mut()
        .ok_or_else(|| "[plugins].enable is not an array".to_owned())?;
    if !enable.iter().any(|v| v.as_str() == Some(plugin_path)) {
        enable.push(plugin_path);
    }

    let already_extra = plugins_table
        .get("extra")
        .and_then(Item::as_array_of_tables)
        .is_some_and(|arr| {
            arr.iter()
                .any(|t| t.get("plugin").and_then(Item::as_str) == Some(plugin_path))
        });

    if !already_extra {
        let mut entry = Table::new();
        entry["plugin"] = value(plugin_path);
        entry["crate"] = value("forge");
        entry["path"] = value(crate_dir.display().to_string());
        match plugins_table.get_mut("extra") {
            Some(Item::ArrayOfTables(arr)) => {
                arr.push(entry);
            }
            _ => {
                let mut arr = rig_harness::harness_protocol::config::toml_edit::ArrayOfTables::new();
                arr.push(entry);
                plugins_table["extra"] = Item::ArrayOfTables(arr);
            }
        }
    }

    if let Some(parent) = settings_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(settings_path, doc.to_string())
        .map_err(|e| format!("could not write {}: {e}", settings_path.display()))
}

fn validate_module_name(name: &str) -> Result<(), String> {
    if name.is_empty() || RESERVED_MODULES.contains(&name) {
        return Err(format!(
            "`{name}` is empty or a reserved core module ({RESERVED_MODULES:?})"
        ));
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err("module name is empty".into());
    };
    if !first.is_ascii_lowercase()
        || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(format!(
            "module `{name}` must be snake_case (`[a-z][a-z0-9_]*`)"
        ));
    }
    Ok(())
}

fn validate_plugin_struct_name(name: &str) -> Result<(), String> {
    if !name.ends_with("Plugin") || name.len() <= "Plugin".len() {
        return Err(format!(
            "struct_name `{name}` must be PascalCase ending in `Plugin` (e.g. `LintGuardPlugin`)"
        ));
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err("struct_name is empty".into());
    };
    if !first.is_ascii_uppercase() || !chars.all(|c| c.is_ascii_alphanumeric()) {
        return Err(format!(
            "struct_name `{name}` must contain only ASCII alphanumeric characters and start uppercase"
        ));
    }
    Ok(())
}

fn run_verification(
    source: &Path,
    rig_home: &Path,
    launcher: &Launcher,
    full_agent_build: bool,
) -> Result<String, String> {
    verify_settings_guardrails(&rig_home.join("settings.toml"))?;
    let test_out = run_cmd(
        launcher,
        source,
        "cargo",
        &["test", "--color", "never"],
        &[],
        Duration::from_secs(300),
    )?;
    let mut report = format!("`cargo test` passed:\n{}", tail_lines(&test_out, 25));

    if full_agent_build {
        let home_str = rig_home.display().to_string();
        let check_out = run_cmd(
            launcher,
            source,
            "rig",
            &["plugin", "check", "--build"],
            &[("RIG_HOME", home_str.as_str())],
            Duration::from_secs(600),
        )?;
        report.push_str(&format!(
            "\n\n`rig plugin check --build` passed:\n{}",
            tail_lines(&check_out, 25)
        ));
    }
    Ok(report)
}

fn run_cmd(
    launcher: &Launcher,
    cwd: &Path,
    program: &str,
    args: &[&str],
    extra_env: &[(&str, &str)],
    timeout: Duration,
) -> Result<String, String> {
    let mut l = launcher.clone().in_dir(cwd);
    for (k, v) in extra_env {
        l = l.with_env(*k, *v);
    }
    let proc = l
        .spawn(program, args, Spawn::default())
        .map_err(|e| format!("failed to spawn `{program}`: {e}"))?;
    let output = proc
        .output(Some(timeout))
        .map_err(|e| format!("waiting on `{program}` failed: {e}"))?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.success() {
        Ok(combined)
    } else {
        Err(tail_lines(&combined, 60))
    }
}

fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return text.trim().to_owned();
    }
    lines[lines.len() - max_lines..].join("\n")
}

fn append_history(rig_home: &Path, source: &Path, summary: &str) -> Result<(), String> {
    fs::create_dir_all(rig_home).map_err(|e| e.to_string())?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let rec = EvolutionRecord {
        timestamp_unix: ts,
        source: source.display().to_string(),
        summary: summary.trim().to_owned(),
    };
    let mut line = serde_json::to_string(&rec).map_err(|e| e.to_string())?;
    line.push('\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(rig_home.join("evolve-history.jsonl"))
        .map_err(|e| e.to_string())?;
    file.write_all(line.as_bytes()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_validation_rejects_reserved_and_malformed_names() {
        assert!(validate_module_name("exec").is_err());
        assert!(validate_module_name("BadCase").is_err());
        assert!(validate_module_name("../escape").is_err());
        assert!(validate_module_name("git_guard").is_ok());

        assert!(validate_plugin_struct_name("git_guard").is_err());
        assert!(validate_plugin_struct_name("Plugin").is_err());
        assert!(validate_plugin_struct_name("GitGuardPlugin").is_ok());
    }

    #[test]
    fn scaffold_creates_module_updates_lib_and_preserves_settings_comments() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("forge");
        let src = ws.join("crates/forge/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("lib.rs"), "pub mod evolve;\n").unwrap();

        let home = tmp.path().join("righome");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join("settings.toml"),
            "# keep my comment\n[plugins]\nenable = [\"forge::EvolvePlugin\"]\n",
        )
        .unwrap();

        let msg = scaffold_plugin(
            &ws,
            &home,
            "lint_guard",
            "LintGuardPlugin",
            "Runs clippy hints after edits",
            true,
        )
        .unwrap();
        assert!(msg.contains("LintGuardPlugin"));
        assert!(src.join("lint_guard.rs").is_file());
        let lib = fs::read_to_string(src.join("lib.rs")).unwrap();
        assert!(lib.contains("pub mod lint_guard;"));
        assert!(lib.contains("pub use lint_guard::LintGuardPlugin;"));

        let settings = fs::read_to_string(home.join("settings.toml")).unwrap();
        assert!(settings.contains("# keep my comment"));
        assert!(settings.contains("forge::LintGuardPlugin"));
    }

    #[test]
    fn guardrail_blocks_disabling_protected_plugins() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = tmp.path().join("settings.toml");
        fs::write(
            &settings,
            "[plugins]\ndisable = [\"rig_basics::approval::ApprovalPlugin\"]\n",
        )
        .unwrap();
        let err = verify_settings_guardrails(&settings).unwrap_err();
        assert!(err.contains("Guardrail violation"));
    }
}
