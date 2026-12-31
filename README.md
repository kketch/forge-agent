# forge

A strongly-typed, self-evolving coding agent in Rust built as hot-reloadable Bevy ECS plugins on top of the [Rig](https://github.com/0xPlaygrounds/rig) `0.48.0-rc.2` coding-agent harness and [`rig_rust_codemode`](https://docs.rs/rig-rust-codemode/).

## Architecture

Rig 0.48 models a coding agent as a **Bevy ECS application** (`rig-ecs` kernel + `rig-harness` runtime) managed by the `rig` launcher, which generates an umbrella agent crate under `$RIG_HOME/project` and hot-rebuilds/restarts it in the active session on `/reload`. `forge` extends this kernel along four strongly-typed seams:

```text
+-----------------------------------------------------------------------+
|                       rig launcher (`/reload`)                        |
|   Generates & hot-swaps `$RIG_HOME/project` preserving live session   |
+-----------------------------------------------------------------------+
          |                       |                        |
          v                       v                        v
+-------------------+   +-------------------+   +-----------------------+
|  ProvidersPlugin  |   |    ExecPlugin     |   |     EvolvePlugin      |
|  Arc<dyn Provide> |   |  Arc<dyn ExecEnv> |   | `forge_evolve` tool + |
|  ProviderRegistry |   |   EnvRegistry     |   |  `RustCodeModePlugin` |
|  Endpoint/Failover|   | Local / Sandbox / |   |  (`run_rust` +        |
|  `/providers` cmd |   | Remote / Hybrid   |   |   `rig_host` bridge)  |
+-------------------+   +-------------------+   +-----------------------+
          |                       |                        |
          +-----------+-----------+-----------+------------+
                      v                       v
          `rig-ecs` (`Models`)    `rig-harness` (`ProjectWorkspace`,
                                   `Processes`, `ProjectRoot`)
```

### 1. Trait-Object Provider Abstraction (`crates/forge/src/providers`)
- **`ProviderBackend` (`Arc<dyn ProviderBackend>`)**: Object-safe trait stored in the Bevy `ProviderRegistry` resource that declares custom vendors (`ProviderId::declare`), registers typed `ModelSpec` entries (context windows, max output tokens, tool support), and installs `Arc<dyn Provide>` handlers into `rig-core`'s `Connector` (`ResMut<Models>`).
- **`EndpointBackend`**: Speaks OpenAI, Anthropic, or Gemini wire protocols against any base URL (Ollama, vLLM, SGLang, LiteLLM, OpenRouter, enterprise gateways) with connect-time environment secret resolution.
- **`FailoverBackend`**: Composes an ordered chain of upstream `vendor/model` targets behind a single virtual `vendor/alias` model, automatically falling back across custom or built-in `Arc<dyn Provide>` backends when credentials are absent.
- **`/providers`**: Slash command reporting live readiness of every registered backend.

### 2. Hot-Reloadable Bevy Plugins & Typed Code Mode (`rig_rust_codemode`)
- All capabilities (`forge::ExecPlugin`, `forge::ProvidersPlugin`, `forge::EvolvePlugin`, and `rig_rust_codemode::RustCodeModePlugin`) are standard Bevy `Plugin` implementations loaded via `$RIG_HOME/settings.toml`.
- **`run_rust` (`rig_rust_codemode`)**: Compiles and runs native Rust programs with arbitrary crates.io dependencies in a shared target cache and calls back into any Rig tool over a Unix socket bridge (`rig_host::call_tool("read", rig_host::json!({"path": "Cargo.toml"}))`).

### 3. Abstracted Execution Environment (`crates/forge/src/exec`)
- **`ExecEnv` (`Arc<dyn ExecEnv>`)**: Object-safe environment trait driving `ProjectWorkspace` (`Arc<dyn Workspace>`), `Processes` (`Launcher`), `ProjectRoot`, and `<execution_environment>` prompt context:
  - **`LocalEnv`**: Direct host execution (`rig_tools::workspace::Local`).
  - **`SandboxEnv`**: Confined child processes via **Bubblewrap** (`bwrap --unshare-all` with read-only `/`, writable project root, optional `extra_writable` cache mounts, and network isolation) or ephemeral **Docker** containers (`docker run --rm -i`).
  - **`RemoteEnv`**: Cloud and remote execution over **OpenSSH**, **Google Cloud Compute Engine** (`gcloud compute ssh`), **Kubernetes pods** (`kubectl exec`), or arbitrary command transports (`rig_tools::remote::Remote`).
  - **`HybridEnv`**: Composes any base `Arc<dyn ExecEnv>` with named remote hosts via `rig_tools::remote::Hosts`, routing `HOST:PATH` operations to cloud machines and unprefixed paths to the base environment.
- **`/env [profile]`**: Inspects or hot-swaps execution profiles at runtime while enforcing a sandbox-downgrade guardrail (`allow_runtime_unsandbox = false` by default).

### 4. Strongly-Typed Self-Evolution (`crates/forge/src/evolve`)
- **`forge_evolve` tool (`EvolveRequest`)**: Derive-typed (`Deserialize` + `JsonSchema`, `#[serde(deny_unknown_fields)]`) Bevy ECS open tool (`add_open_tool`) supporting:
  - `status`: Discovers `impl Plugin` structs across `crates/forge/src` and reads `$RIG_HOME/evolve-history.jsonl`.
  - `scaffold_plugin`: Validates Rust `snake_case` / `PascalCase` identifiers, generates a new Bevy `Plugin` module with an automatic `rig_harness::stage_conflicts` unit test, exports it in `lib.rs`, and performs comment-preserving `toml_edit` registration in `$RIG_HOME/settings.toml`.
  - `verify`: Runs `cargo test` and optional `rig plugin check --build` (full agent compilation + ECS `AgentPass` schedule conflict verification).
  - `queue_reload`: Runs a preflight `cargo check --tests`, enforces security guardrails (refusing to disable `ApprovalPlugin` or `forge::ExecPlugin`), records an audit entry, and triggers `/reload` for atomic staged rebuild + session-preserving hot restart (`rig --safe` remains the recovery fallback).

## Quickstart

```bash
# 1. Install the matching Rig 0.48.0-rc.2 launcher
cargo install rig --version 0.48.0-rc.2 --locked

# 2. Install the example configuration (adjust paths if needed)
mkdir -p ~/.rig
cp /home/antigravity/forge/settings.example.toml ~/.rig/settings.toml

# 3. Verify plugin listing, full agent build, and Bevy ECS stage ordering
rig plugin list
rig plugin check --build

# 4. Launch the coding agent
rig
```

## Testing

```bash
cd /home/antigravity/forge
cargo test
```
