//! `forge`: hot-reloadable Bevy plugins for the [Rig](https://github.com/0xPlaygrounds/rig)
//! coding agent harness.
//!
//! - [`providers::ProvidersPlugin`]: trait-object [`providers::ProviderBackend`]
//!   registry (`Arc<dyn ProviderBackend>`) feeding `rig-core`'s `Connector`
//!   (`Arc<dyn Provide>`), with OpenAI/Anthropic/Gemini endpoints and
//!   multi-provider failover routing (`/providers`).
//! - [`exec::ExecPlugin`]: trait-object [`exec::ExecEnv`] abstraction
//!   (`Arc<dyn ExecEnv>`) supporting local, sandboxed (`bubblewrap`, `docker`),
//!   remote/cloud (`ssh`, `gcloud compute ssh`, `kubectl exec`, custom
//!   transport), and hybrid `HOST:PATH` multi-host execution (`/env`).
//! - [`evolve::EvolvePlugin`]: strongly-typed `forge_evolve` ECS tool and
//!   `/evolve` command for inspecting, scaffolding, verifying (`cargo test` +
//!   `rig plugin check --build`), auditing, and hot-reloading new Bevy plugins
//!   in place via `/reload`.

pub mod evolve;
pub mod exec;
pub mod providers;

use bevy_app::{PluginGroup, PluginGroupBuilder};

pub use evolve::EvolvePlugin;
pub use exec::ExecPlugin;
pub use providers::ProvidersPlugin;

/// Convenience [`PluginGroup`] bundling all three `forge` plugins for embedded
/// Bevy apps and integration tests.
pub struct ForgePlugins;

impl PluginGroup for ForgePlugins {
    fn build(self) -> PluginGroupBuilder {
        PluginGroupBuilder::start::<Self>()
            .add(ExecPlugin)
            .add(ProvidersPlugin)
            .add(EvolvePlugin)
    }
}

#[cfg(test)]
mod tests {
    use bevy_app::App;
    use bevy_ecs::prelude::Name;
    use rig_ecs::commands::SlashCommand;
    use rig_ecs::tools::ToolDef;

    use super::*;
    use crate::exec::{ActiveEnv, EnvRegistry, EnvTier};
    use crate::providers::ProviderRegistry;

    #[test]
    fn forge_plugins_mount_cleanly_with_zero_stage_conflicts() {
        let mut app = App::new();
        app.add_plugins((
            rig_ecs::AgentPlugin,
            rig_ecs::commands::CommandPlugin,
            ForgePlugins,
        ));

        let conflicts = rig_harness::stage_conflicts(app.world_mut());
        assert!(
            conflicts.is_empty(),
            "unexpected AgentPass stage conflicts: {conflicts:?}"
        );

        // Verify trait-object resources were installed:
        assert_eq!(
            app.world().resource::<ActiveEnv>().0.tier(),
            EnvTier::Local
        );
        assert!(app.world().resource::<EnvRegistry>().get("local").is_some());
        assert!(app.world().contains_resource::<ProviderRegistry>());

        // Verify strongly-typed `forge_evolve` tool entity is registered:
        let world = app.world_mut();
        let has_evolve_tool = world
            .query::<&ToolDef>()
            .iter(world)
            .any(|def| def.0.name == "forge_evolve");
        assert!(has_evolve_tool, "expected `forge_evolve` ToolDef entity");

        // Verify slash commands `/env`, `/providers`, `/evolve` are registered:
        let commands: Vec<String> = world
            .query::<(&Name, &SlashCommand)>()
            .iter(world)
            .map(|(n, _)| n.as_str().to_owned())
            .collect();
        for expected in ["/env", "/providers", "/evolve"] {
            assert!(
                commands.iter().any(|c| c == expected),
                "missing slash command {expected} in {commands:?}"
            );
        }
    }
}
