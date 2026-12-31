use std::collections::BTreeMap;
use std::sync::Arc;

use bevy_app::{App, Plugin};
use bevy_ecs::prelude::*;
use rig_ecs::agent::ActiveTurn;
use rig_ecs::commands::{AppCommandsExt, CommandArgs};
use rig_harness::harness_protocol::env;
use rig_harness::prelude::*;

use super::{EnvTier, ExecEnv, ExecError, ExecSettings, LocalEnv};

/// Currently active trait-object execution environment (`Res<ActiveEnv>`).
#[derive(Resource, Clone)]
pub struct ActiveEnv(pub Arc<dyn ExecEnv>);

/// Named trait-object execution profiles available for inspection and `/env` switching.
#[derive(Resource, Clone, Default)]
pub struct EnvRegistry {
    profiles: BTreeMap<String, Arc<dyn ExecEnv>>,
    allow_runtime_unsandbox: bool,
}

impl EnvRegistry {
    pub fn get(&self, name: &str) -> Option<Arc<dyn ExecEnv>> {
        self.profiles.get(name).cloned()
    }

    pub fn names(&self) -> impl Iterator<Item = (&str, &Arc<dyn ExecEnv>)> {
        self.profiles.iter().map(|(k, v)| (k.as_str(), v))
    }

    pub fn register(&mut self, name: impl Into<String>, env: Arc<dyn ExecEnv>) {
        self.profiles.insert(name.into(), env);
    }
}

/// Tracks the `<execution_environment>` prompt entity so runtime `/env`
/// switches update it cleanly via `set_if_neq`.
#[derive(Resource, Clone, Copy)]
pub struct EnvPromptEntity(pub Entity);

/// Hot-reloadable Bevy plugin that installs the `[forge_exec]` environment into
/// [`ProjectWorkspace`], [`Processes`], and [`ProjectRoot`], and provides `/env`.
#[derive(Default)]
pub struct ExecPlugin;

impl Plugin for ExecPlugin {
    fn build(&self, app: &mut App) {
        app.add_setting::<ExecSettings>("forge_exec");
        let settings = app.world().resource::<ExecSettings>().clone();

        let active_env = settings.active.build().unwrap_or_else(|err| {
            eprintln!("forge_exec: {err}; falling back to local");
            Arc::new(LocalEnv)
        });

        let mut registry = EnvRegistry {
            profiles: BTreeMap::new(),
            allow_runtime_unsandbox: settings.allow_runtime_unsandbox,
        };
        registry.register("local", Arc::new(LocalEnv));
        registry.register("default", active_env.clone());
        for (name, profile) in &settings.profiles {
            match profile.build() {
                Ok(built) => registry.register(name.clone(), built),
                Err(err) => eprintln!("forge_exec.profiles.{name}: {err}"),
            }
        }

        let workspace = active_env.workspace().unwrap_or_else(|err| {
            eprintln!("forge_exec workspace error: {err}; falling back to local");
            Arc::new(rig_tools::workspace::Local)
        });

        app.insert_resource(ProjectWorkspace(workspace));
        app.init_resource::<Processes>();
        app.world()
            .resource::<Processes>()
            .set(active_env.launcher().without_env(env::AGENT_ONLY));
        if let Some(root) = active_env.project_root() {
            app.insert_resource(ProjectRoot(root));
        }

        let prompt_entity = app
            .world_mut()
            .spawn(PromptSection::new(
                PromptSection::ORDER_ENVIRONMENT,
                "execution_environment",
                active_env.describe(),
            ))
            .id();

        app.insert_resource(EnvPromptEntity(prompt_entity));
        app.insert_resource(ActiveEnv(active_env));
        app.insert_resource(registry);
        app.add_command(
            "env",
            "Inspect or switch execution environment (`/env` or `/env <profile>`)",
            env_command,
        );
    }
}

fn env_command(
    In(cmd): In<CommandArgs>,
    mut active: ResMut<ActiveEnv>,
    registry: Res<EnvRegistry>,
    mut project_ws: ResMut<ProjectWorkspace>,
    mut project_root: ResMut<ProjectRoot>,
    processes: Res<Processes>,
    prompt_entity: Res<EnvPromptEntity>,
    mut prompts: Query<&mut PromptSection>,
    turns: Query<(), With<ActiveTurn>>,
    mut notices: MessageWriter<Notice>,
) {
    let target = cmd.args.trim();
    if target.is_empty() {
        let profiles: Vec<String> = registry
            .names()
            .map(|(name, env)| format!("{name} ({})", env.label()))
            .collect();
        notices.write(Notice::info(
            cmd.agent,
            format!(
                "Active environment: {} — {}\nAvailable profiles: {}",
                active.0.label(),
                active.0.describe(),
                profiles.join(", ")
            ),
        ));
        return;
    }

    if turns.contains(cmd.agent) {
        notices.write(Notice::turn_running(cmd.agent));
        return;
    }

    let Some(next) = registry.get(target) else {
        notices.write(Notice::error(
            cmd.agent,
            format!("{}. Run `/env` to list profiles.", ExecError::UnknownProfile(target.into())),
        ));
        return;
    };

    if active.0.tier() == EnvTier::Sandboxed
        && next.tier() == EnvTier::Local
        && !registry.allow_runtime_unsandbox
    {
        notices.write(Notice::error(
            cmd.agent,
            "Refusing to downgrade from a sandboxed environment to unconfined `local` at runtime (set `allow_runtime_unsandbox = true` in `[forge_exec]` to permit).",
        ));
        return;
    }

    let next_ws = match next.workspace() {
        Ok(ws) => ws,
        Err(err) => {
            notices.write(Notice::error(
                cmd.agent,
                format!("Could not initialize workspace `{target}`: {err}"),
            ));
            return;
        }
    };

    project_ws.0 = next_ws;
    processes.set(next.launcher().without_env(env::AGENT_ONLY));
    if let Some(root) = next.project_root() {
        project_root.0 = root;
    }
    if let Ok(mut section) = prompts.get_mut(prompt_entity.0) {
        let desc = next.describe();
        if section.text != desc {
            section.text = desc;
        }
    }
    active.0 = next.clone();
    notices.write(Notice::info(
        cmd.agent,
        format!("Switched execution environment to `{target}` ({}).", next.label()),
    ));
}
