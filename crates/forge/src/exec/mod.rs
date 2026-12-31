//! Abstracted execution environments: *where* the coding agent's tools act.
//!
//! [`ExecEnv`] is an object-safe trait (`Arc<dyn ExecEnv>`) bridging onto
//! `rig-tools`'s [`Workspace`] (filesystem reads/writes, atomic CAS, search,
//! file watching, and project command spawning) and [`Launcher`] (wrapper
//! prefix and sanitized environment for child processes, including
//! `rig_rust_codemode`'s `run_rust` builds).
//!
//! Four concrete environments are provided out of the box:
//! - [`LocalEnv`]: direct execution on the host machine.
//! - [`SandboxEnv`]: isolated process execution via Linux `bubblewrap` user
//!   namespaces or throwaway `docker` containers, with explicit writable roots
//!   and network policy.
//! - [`RemoteEnv`]: remote or cloud execution over SSH, Google Cloud Compute
//!   Engine (`gcloud compute ssh`), Kubernetes pods (`kubectl exec`), or any
//!   custom command transport.
//! - [`HybridEnv`]: composes any base `Arc<dyn ExecEnv>` with named remote/cloud
//!   hosts via [`Hosts`], routing `HOST:PATH` operations remotely and all other
//!   paths to the base environment.

mod plugin;

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use rig_tools::process::Launcher;
use rig_tools::remote::{Hosts, Remote};
use rig_tools::workspace::{Local, Workspace};
use serde::Deserialize;

pub use plugin::{ActiveEnv, EnvPromptEntity, EnvRegistry, ExecPlugin};

/// High-level environment tier for policy checks and guardrails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvTier {
    Local,
    Sandboxed,
    Remote,
    Hybrid,
}

/// Object-safe execution environment abstraction (`Arc<dyn ExecEnv>`).
pub trait ExecEnv: Send + Sync + 'static {
    /// Tier classification (used by runtime sandboxing guardrails).
    fn tier(&self) -> EnvTier;
    /// Short identifier for status displays and `/env` (`local`, `sandbox:bwrap`, `remote:gpu`).
    fn label(&self) -> String;
    /// Builds the [`Workspace`] through which all file tools and `spawn` calls act.
    fn workspace(&self) -> io::Result<Arc<dyn Workspace>>;
    /// Returns the [`Launcher`] policy applied to child processes (including `run_rust`).
    fn launcher(&self) -> Launcher;
    /// Project root inside the target environment, when distinct from host `cwd`.
    fn project_root(&self) -> Option<PathBuf>;
    /// Concise capability & confinement sentence injected into `<execution_environment>`.
    fn describe(&self) -> String;
}

/// Direct execution on the local machine without confinement.
#[derive(Debug, Default, Clone)]
pub struct LocalEnv;

impl ExecEnv for LocalEnv {
    fn tier(&self) -> EnvTier {
        EnvTier::Local
    }
    fn label(&self) -> String {
        "local".into()
    }
    fn workspace(&self) -> io::Result<Arc<dyn Workspace>> {
        Ok(Arc::new(Local))
    }
    fn launcher(&self) -> Launcher {
        Launcher::default()
    }
    fn project_root(&self) -> Option<PathBuf> {
        None
    }
    fn describe(&self) -> String {
        "Tools and `run_rust` programs execute directly on the local host without sandbox confinement.".into()
    }
}

/// Confinement backend for [`SandboxEnv`].
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "backend", rename_all = "kebab-case")]
pub enum Backend {
    /// Linux user/mount/PID/network namespaces via `bwrap`: read-only `/`,
    /// writable project root and optional extra writable bind mounts (e.g. `RIG_HOME`
    /// cache so `rig_rust_codemode` can compile and connect to its tool bridge socket).
    Bubblewrap {
        #[serde(default)]
        extra_writable: Vec<PathBuf>,
    },
    /// Ephemeral OCI container per command with the project root bind-mounted.
    Docker {
        image: String,
        #[serde(default)]
        extra_args: Vec<String>,
    },
}

/// Sandboxed execution environment: host-backed workspace files, confined child processes.
#[derive(Debug, Clone)]
pub struct SandboxEnv {
    pub backend: Backend,
    pub root: PathBuf,
    pub network: bool,
}

impl SandboxEnv {
    /// Command wrapper prefix applied to `Launcher::wrapped`.
    pub fn prefix(&self) -> Vec<String> {
        let root = self.root.display().to_string();
        match &self.backend {
            Backend::Bubblewrap { extra_writable } => {
                let mut argv: Vec<String> = ["bwrap", "--die-with-parent", "--unshare-all"]
                    .map(String::from)
                    .into();
                if self.network {
                    argv.push("--share-net".into());
                }
                for tok in [
                    "--ro-bind",
                    "/",
                    "/",
                    "--bind",
                    &root,
                    &root,
                    "--tmpfs",
                    "/tmp",
                    "--dev",
                    "/dev",
                    "--proc",
                    "/proc",
                ] {
                    argv.push(tok.into());
                }
                for dir in extra_writable {
                    let d = dir.display().to_string();
                    argv.extend(["--bind".into(), d.clone(), d]);
                }
                argv.extend(["--chdir".into(), root]);
                argv
            }
            Backend::Docker { image, extra_args } => {
                let mut argv: Vec<String> = ["docker", "run", "--rm", "-i"].map(String::from).into();
                if !self.network {
                    argv.extend(["--network".into(), "none".into()]);
                }
                argv.extend([
                    "-v".into(),
                    format!("{root}:{root}"),
                    "-w".into(),
                    root,
                ]);
                argv.extend(extra_args.iter().cloned());
                argv.push(image.clone());
                argv
            }
        }
    }
}

impl ExecEnv for SandboxEnv {
    fn tier(&self) -> EnvTier {
        EnvTier::Sandboxed
    }
    fn label(&self) -> String {
        match &self.backend {
            Backend::Bubblewrap { .. } => "sandbox:bwrap".into(),
            Backend::Docker { image, .. } => format!("sandbox:docker:{image}"),
        }
    }
    fn workspace(&self) -> io::Result<Arc<dyn Workspace>> {
        Ok(Arc::new(Local))
    }
    fn launcher(&self) -> Launcher {
        Launcher::default().wrapped(self.prefix())
    }
    fn project_root(&self) -> Option<PathBuf> {
        Some(self.root.clone())
    }
    fn describe(&self) -> String {
        format!(
            "Processes run inside `{}`: read-only system, writable project root `{}`, network {}.",
            self.label(),
            self.root.display(),
            if self.network { "enabled" } else { "isolated" }
        )
    }
}

/// Strongly-typed remote / cloud transport specification.
///
/// Compiles down to an argv command prefix whose final argument is the remote
/// shell line executed on the target machine, matching `rig_tools::remote::Remote`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "protocol", rename_all = "kebab-case")]
pub enum CloudTransport {
    /// Raw command transport (e.g. `["ssh", "-o", "BatchMode=yes", "dev@box"]` or `["koh", "exec", "vm", "--sh"]`).
    Command { argv: Vec<String> },
    /// Standard OpenSSH transport in non-interactive batch mode.
    Ssh {
        target: String,
        #[serde(default)]
        port: Option<u16>,
        #[serde(default)]
        identity_file: Option<PathBuf>,
    },
    /// Google Cloud Compute Engine VM via `gcloud compute ssh`.
    GcpCompute {
        instance: String,
        #[serde(default)]
        zone: Option<String>,
        #[serde(default)]
        project: Option<String>,
    },
    /// Kubernetes pod / cloud devcontainer via `kubectl exec`.
    Kubernetes {
        pod: String,
        #[serde(default)]
        namespace: Option<String>,
        #[serde(default)]
        container: Option<String>,
    },
}

impl CloudTransport {
    /// Materializes the transport argv passed to [`Remote::new`].
    pub fn to_argv(&self) -> Result<Vec<String>, ExecError> {
        match self {
            Self::Command { argv } => {
                if argv.is_empty() {
                    return Err(ExecError::EmptyTransport);
                }
                Ok(argv.clone())
            }
            Self::Ssh {
                target,
                port,
                identity_file,
            } => {
                if target.trim().is_empty() {
                    return Err(ExecError::EmptyTarget("ssh target"));
                }
                let mut argv = vec![
                    "ssh".into(),
                    "-o".into(),
                    "BatchMode=yes".into(),
                ];
                if let Some(p) = port {
                    argv.extend(["-p".into(), p.to_string()]);
                }
                if let Some(id) = identity_file {
                    argv.extend(["-i".into(), id.display().to_string()]);
                }
                argv.push(target.clone());
                Ok(argv)
            }
            Self::GcpCompute {
                instance,
                zone,
                project,
            } => {
                if instance.trim().is_empty() {
                    return Err(ExecError::EmptyTarget("gcp-compute instance"));
                }
                let mut argv = vec![
                    "gcloud".into(),
                    "compute".into(),
                    "ssh".into(),
                    instance.clone(),
                    "--quiet".into(),
                ];
                if let Some(z) = zone {
                    argv.extend(["--zone".into(), z.clone()]);
                }
                if let Some(p) = project {
                    argv.extend(["--project".into(), p.clone()]);
                }
                argv.push("--command".into());
                Ok(argv)
            }
            Self::Kubernetes {
                pod,
                namespace,
                container,
            } => {
                if pod.trim().is_empty() {
                    return Err(ExecError::EmptyTarget("kubernetes pod"));
                }
                let mut argv = vec!["kubectl".into(), "exec".into(), "-i".into()];
                if let Some(ns) = namespace {
                    argv.extend(["-n".into(), ns.clone()]);
                }
                if let Some(c) = container {
                    argv.extend(["-c".into(), c.clone()]);
                }
                argv.extend([pod.clone(), "--".into(), "sh".into(), "-c".into()]);
                Ok(argv)
            }
        }
    }
}

/// Remote or cloud execution environment where all file operations and
/// workspace commands run on a remote host/VM/pod.
#[derive(Debug, Clone)]
pub struct RemoteEnv {
    pub name: String,
    pub transport: Vec<String>,
    pub root: PathBuf,
}

impl RemoteEnv {
    pub fn into_remote(&self) -> io::Result<Remote> {
        Remote::new(self.name.clone(), self.transport.clone(), Launcher::default)
    }
}

impl ExecEnv for RemoteEnv {
    fn tier(&self) -> EnvTier {
        EnvTier::Remote
    }
    fn label(&self) -> String {
        format!("remote:{}", self.name)
    }
    fn workspace(&self) -> io::Result<Arc<dyn Workspace>> {
        Ok(Arc::new(self.into_remote()?))
    }
    fn launcher(&self) -> Launcher {
        Launcher::default()
    }
    fn project_root(&self) -> Option<PathBuf> {
        Some(self.root.clone())
    }
    fn describe(&self) -> String {
        format!(
            "Workspace files and commands execute on remote/cloud target `{}` at `{}` (via `{}`).",
            self.name,
            self.root.display(),
            self.transport.first().map_or("transport", String::as_str)
        )
    }
}

/// Hybrid multi-host environment composing a base `Arc<dyn ExecEnv>` (local or
/// sandboxed) with named cloud/remote targets reachable via `HOST:PATH` syntax.
#[derive(Clone)]
pub struct HybridEnv {
    pub base: Arc<dyn ExecEnv>,
    pub remotes: Vec<RemoteEnv>,
}

impl ExecEnv for HybridEnv {
    fn tier(&self) -> EnvTier {
        EnvTier::Hybrid
    }
    fn label(&self) -> String {
        let names: Vec<&str> = self.remotes.iter().map(|r| r.name.as_str()).collect();
        format!("hybrid({}+[{}])", self.base.label(), names.join(","))
    }
    fn workspace(&self) -> io::Result<Arc<dyn Workspace>> {
        let inner = self.base.workspace()?;
        let remotes = self
            .remotes
            .iter()
            .map(RemoteEnv::into_remote)
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Arc::new(Hosts::new(inner, remotes)))
    }
    fn launcher(&self) -> Launcher {
        self.base.launcher()
    }
    fn project_root(&self) -> Option<PathBuf> {
        self.base.project_root()
    }
    fn describe(&self) -> String {
        let hosts: Vec<String> = self
            .remotes
            .iter()
            .map(|r| format!("{}:{}", r.name, r.root.display()))
            .collect();
        format!(
            "{} Additional remote/cloud hosts reachable via `HOST:PATH`: {}.",
            self.base.describe(),
            hosts.join(", ")
        )
    }
}

/// Declarative remote host entry in TOML/JSON settings.
#[derive(Debug, Clone, Deserialize)]
pub struct RemoteDecl {
    pub name: String,
    pub root: PathBuf,
    #[serde(flatten)]
    pub transport: CloudTransport,
}

impl RemoteDecl {
    pub fn build(&self) -> Result<RemoteEnv, ExecError> {
        if self.name.is_empty()
            || self.name.contains([':', '/'])
            || self.name.contains(char::is_whitespace)
        {
            return Err(ExecError::InvalidHostName(self.name.clone()));
        }
        Ok(RemoteEnv {
            name: self.name.clone(),
            transport: self.transport.to_argv()?,
            root: self.root.clone(),
        })
    }
}

/// Single execution environment profile specification.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ExecProfile {
    #[default]
    Local,
    Sandbox {
        #[serde(flatten)]
        backend: Backend,
        root: PathBuf,
        #[serde(default)]
        network: bool,
    },
    Remote {
        #[serde(flatten)]
        remote: RemoteDecl,
    },
    Hybrid {
        base: Box<ExecProfile>,
        remotes: Vec<RemoteDecl>,
    },
}

/// Errors encountered while validating or constructing an [`ExecEnv`].
#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("remote transport command argv cannot be empty")]
    EmptyTransport,
    #[error("{0} cannot be empty")]
    EmptyTarget(&'static str),
    #[error("invalid remote host name `{0}` (must be non-empty without `:`, `/`, or whitespace)")]
    InvalidHostName(String),
    #[error("unknown execution profile `{0}`")]
    UnknownProfile(String),
}

impl ExecProfile {
    /// Materializes this declarative profile into an `Arc<dyn ExecEnv>` trait object.
    pub fn build(&self) -> Result<Arc<dyn ExecEnv>, ExecError> {
        match self {
            Self::Local => Ok(Arc::new(LocalEnv)),
            Self::Sandbox {
                backend,
                root,
                network,
            } => Ok(Arc::new(SandboxEnv {
                backend: backend.clone(),
                root: root.clone(),
                network: *network,
            })),
            Self::Remote { remote } => Ok(Arc::new(remote.build()?)),
            Self::Hybrid { base, remotes } => {
                let base_env = base.build()?;
                let built = remotes
                    .iter()
                    .map(RemoteDecl::build)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Arc::new(HybridEnv {
                    base: base_env,
                    remotes: built,
                }))
            }
        }
    }
}

/// Top-level `[forge_exec]` settings table: selects the active environment and
/// optional named profiles that `/env <name>` can switch between at runtime.
#[derive(Debug, Clone, Deserialize, Default, bevy_ecs::prelude::Resource)]
pub struct ExecSettings {
    /// Active inline profile (`kind = "local" | "sandbox" | "remote" | "hybrid"`).
    #[serde(flatten)]
    pub active: ExecProfile,
    /// Optional named profiles for hot-switching via `/env <profile>`.
    #[serde(default)]
    pub profiles: BTreeMap<String, ExecProfile>,
    /// When false (default), `/env` refuses to downgrade from a `Sandboxed`
    /// profile to an unconfined `Local` profile during a running session.
    #[serde(default)]
    pub allow_runtime_unsandbox: bool,
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn parse(json: &str) -> ExecProfile {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn local_is_default() {
        let env = ExecProfile::default().build().unwrap();
        assert_eq!(env.tier(), EnvTier::Local);
        assert_eq!(env.label(), "local");
    }

    #[test]
    fn bwrap_wraps_and_binds_extra_writable() {
        let env = parse(
            r#"{
                "kind": "sandbox",
                "backend": "bubblewrap",
                "root": "/work",
                "extra_writable": ["/tmp/rig-cache"]
            }"#,
        )
        .build()
        .unwrap();
        assert_eq!(env.tier(), EnvTier::Sandboxed);
        let launcher = env.launcher();
        assert_eq!(launcher.prefix[0], "bwrap");
        assert!(!launcher.prefix.iter().any(|a| a == "--share-net"));
        assert!(launcher.prefix.iter().any(|a| a == "/tmp/rig-cache"));
        assert_eq!(env.project_root().unwrap(), PathBuf::from("/work"));
    }

    #[test]
    fn docker_prefix_mounts_root_and_network() {
        let env = parse(
            r#"{
                "kind": "sandbox",
                "backend": "docker",
                "image": "rust:1.86",
                "root": "/workspace",
                "network": true
            }"#,
        )
        .build()
        .unwrap();
        let prefix = env.launcher().prefix;
        assert!(prefix.iter().any(|a| a == "rust:1.86"));
        assert!(!prefix.iter().any(|a| a == "none"));
    }

    #[test]
    fn cloud_transports_compile_to_valid_remote_workspaces() {
        let gcp = parse(
            r#"{
                "kind": "remote",
                "name": "tpu",
                "root": "/srv/repo",
                "protocol": "gcp-compute",
                "instance": "trainer-1",
                "zone": "europe-west1-b",
                "project": "ml-prod"
            }"#,
        )
        .build()
        .unwrap();
        assert_eq!(gcp.label(), "remote:tpu");
        let ws = gcp.workspace().unwrap();
        assert_eq!(ws.host(), Some("tpu"));

        let k8s = parse(
            r#"{
                "kind": "remote",
                "name": "pod",
                "root": "/app",
                "protocol": "kubernetes",
                "pod": "dev-0",
                "namespace": "agents"
            }"#,
        )
        .build()
        .unwrap();
        assert_eq!(k8s.workspace().unwrap().host(), Some("pod"));
    }

    #[test]
    fn hybrid_routes_prefixed_paths_to_cloud_and_rest_to_base() {
        let hybrid = parse(
            r#"{
                "kind": "hybrid",
                "base": {"kind": "local"},
                "remotes": [{
                    "name": "cloud",
                    "root": "/srv/app",
                    "protocol": "ssh",
                    "target": "dev@cloud.example.com",
                    "port": 2222
                }]
            }"#,
        )
        .build()
        .unwrap();

        let ws = hybrid.workspace().unwrap();
        assert_eq!(ws.host(), None);
        assert_eq!(ws.host_for(Path::new("src/lib.rs")), None);
        assert_eq!(ws.host_for(Path::new("cloud:/srv/app/Cargo.toml")), Some("cloud"));
    }
}
