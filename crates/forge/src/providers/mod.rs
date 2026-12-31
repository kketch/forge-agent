//! Trait-object provider abstraction on top of `rig-core`'s [`Connector`].
//!
//! `rig-core` dispatches completions through `Arc<dyn Provide>` per vendor.
//! [`ProviderBackend`] lifts vendor declaration, model catalog registration,
//! wire-protocol adaptation (OpenAI, Anthropic, Gemini), and trait-object
//! failover composition into an object-safe runtime registry
//! ([`ProviderRegistry`]) configured via `[forge_providers]` in `settings.toml`
//! or mutated dynamically by other Bevy plugins.

use std::sync::Arc;

use bevy_app::{App, Plugin};
use bevy_ecs::prelude::*;
use rig_core::catalog::{Catalog, Connector, ModelSpec, Provide, Transport};
use rig_core::providers::registry::{ConnectError, ConnectOptions, Format, ProviderId};
use rig_core::serve::ErasedHandler;
use rig_ecs::commands::{AppCommandsExt, NoArgs};
use rig_ecs::model::Models;
use rig_harness::prelude::*;
use serde::Deserialize;

/// Object-safe provider backend that registers a vendor, its strongly-typed
/// model declarations, and an `Arc<dyn Provide>` handler factory into a
/// [`Connector`].
pub trait ProviderBackend: Send + Sync + 'static {
    /// Vendor identifier (the `vendor` prefix in `vendor/model`).
    fn vendor(&self) -> &str;

    /// Human-readable summary for `/providers` and diagnostics.
    fn summary(&self) -> String;

    /// Model IDs declared by this backend.
    fn declared_models(&self) -> Vec<String>;

    /// Registers models and the `Provide` implementation into `connector`.
    fn register(&self, connector: &mut Connector) -> Result<(), ProviderError>;
}

/// Errors produced when registering or connecting a [`ProviderBackend`].
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("invalid vendor identifier `{vendor}`: {reason}")]
    InvalidVendor { vendor: String, reason: String },
    #[error("built-in wire dialect `{0}` is unavailable in rig-core catalog")]
    MissingWireDialect(&'static str),
    #[error("failover route `{vendor}` requires at least one target (`vendor/model`)")]
    EmptyFailoverTargets { vendor: String },
    #[error("malformed failover target `{target}` (expected `vendor/model`)")]
    MalformedTarget { target: String },
}

/// Runtime Bevy resource holding registered trait-object backends
/// (`Arc<dyn ProviderBackend>`), allowing other plugins to inspect or add
/// providers dynamically.
#[derive(Resource, Clone, Default)]
pub struct ProviderRegistry {
    backends: Vec<Arc<dyn ProviderBackend>>,
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a trait-object backend into both this registry and `connector`.
    pub fn register(
        &mut self,
        backend: Arc<dyn ProviderBackend>,
        connector: &mut Connector,
    ) -> Result<(), ProviderError> {
        backend.register(connector)?;
        self.backends.retain(|b| b.vendor() != backend.vendor());
        self.backends.push(backend);
        Ok(())
    }

    pub fn backends(&self) -> &[Arc<dyn ProviderBackend>] {
        &self.backends
    }
}

/// Strongly-typed model capability declaration for a custom endpoint.
#[derive(Debug, Clone, Deserialize)]
pub struct ModelDecl {
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default = "default_true")]
    pub tools: bool,
}

fn default_true() -> bool {
    true
}

/// Supported wire protocol grammars.
#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Wire {
    #[default]
    Openai,
    Anthropic,
    Gemini,
}

impl Wire {
    pub fn dialect_vendor(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }
}

impl From<Wire> for Format {
    fn from(wire: Wire) -> Self {
        match wire {
            Wire::Openai => Format::OpenAi,
            Wire::Anthropic => Format::Anthropic,
            Wire::Gemini => Format::Gemini,
        }
    }
}

/// Any HTTP endpoint speaking OpenAI, Anthropic, or Gemini wire format:
/// Ollama, vLLM, SGLang, LiteLLM, OpenRouter, or an enterprise cloud gateway.
#[derive(Debug, Clone, Deserialize)]
pub struct EndpointBackend {
    pub vendor: String,
    pub base_url: String,
    /// Environment variable holding the API key; omit for unauthenticated local servers.
    #[serde(default)]
    pub key_env: Option<String>,
    /// Optional account header (`ChatGPT-Account-Id` style).
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub format: Wire,
    pub models: Vec<ModelDecl>,
}

impl ProviderBackend for EndpointBackend {
    fn vendor(&self) -> &str {
        &self.vendor
    }

    fn summary(&self) -> String {
        let auth = match &self.key_env {
            Some(var) => {
                let state = if std::env::var_os(var).is_some() {
                    "set"
                } else {
                    "unset"
                };
                format!("env:{var} ({state})")
            }
            None => "no-auth".into(),
        };
        format!(
            "{} -> {} [{:?}, {}] ({} models)",
            self.vendor,
            self.base_url,
            self.format,
            auth,
            self.models.len()
        )
    }

    fn declared_models(&self) -> Vec<String> {
        self.models
            .iter()
            .map(|m| format!("{}/{}", self.vendor, m.id))
            .collect()
    }

    fn register(&self, connector: &mut Connector) -> Result<(), ProviderError> {
        let id = ProviderId::declare(&self.vendor).map_err(|e| ProviderError::InvalidVendor {
            vendor: self.vendor.clone(),
            reason: e.to_string(),
        })?;

        for decl in &self.models {
            let mut spec = ModelSpec::new(id, decl.id.clone()).with_tools(decl.tools);
            if let Some(name) = &decl.display_name {
                spec = spec.with_display_name(name.clone());
            }
            if let Some(window) = decl.context_window {
                spec = spec.with_context_window(window);
            }
            if let Some(max_out) = decl.max_output_tokens {
                spec = spec.with_max_output_tokens(max_out);
            }
            connector.catalog_mut().insert(spec);
        }

        let dialect = self.format.dialect_vendor();
        let base_provider = ProviderId::catalog(dialect)
            .ok_or(ProviderError::MissingWireDialect(dialect))?;

        let vendor_name = self.vendor.clone();
        let key_env = self.key_env.clone();
        let base_url = self.base_url.clone();
        let format: Format = self.format.into();
        let account_id = self.account_id.clone();

        // Resolve credentials dynamically at connect time so secrets rotated in
        // the environment take effect immediately without rebuilding.
        connector.provide(
            id,
            move |spec: &ModelSpec, catalog: &Catalog, transport: &Transport| -> Result<ErasedHandler, ConnectError> {
                let key = match &key_env {
                    Some(var) => std::env::var(var).map_err(|_| ConnectError::MissingKey {
                        vendor: vendor_name.clone(),
                        tried: vec![std::borrow::Cow::Owned(var.clone())],
                    })?,
                    None => "local-no-key".to_owned(),
                };
                let mut opts = ConnectOptions::new()
                    .base_url(base_url.clone())
                    .format(format)
                    .api_key(key);
                if let Some(acct) = &account_id {
                    opts = opts.account_id(acct.clone());
                }
                let mut mapped = ModelSpec::new(base_provider, spec.id.clone())
                    .with_tools(spec.tools);
                if let Some(w) = spec.context_window {
                    mapped = mapped.with_context_window(w);
                }
                if let Some(o) = spec.max_output_tokens {
                    mapped = mapped.with_max_output_tokens(o);
                }
                opts.handler(&mapped, catalog, transport)
            },
        );
        Ok(())
    }
}

/// Trait-object composite provider that exposes virtual `vendor/<alias>` models
/// and tries an ordered chain of upstream `vendor/model` targets, falling back
/// automatically when an upstream lacks credentials or cannot connect.
#[derive(Debug, Clone, Deserialize)]
pub struct FailoverBackend {
    pub vendor: String,
    pub alias: String,
    /// Ordered list of `vendor/model` references to try.
    pub targets: Vec<String>,
    #[serde(default)]
    pub context_window: Option<u32>,
}

impl ProviderBackend for FailoverBackend {
    fn vendor(&self) -> &str {
        &self.vendor
    }

    fn summary(&self) -> String {
        format!(
            "{}/{} -> failover [{}]",
            self.vendor,
            self.alias,
            self.targets.join(" -> ")
        )
    }

    fn declared_models(&self) -> Vec<String> {
        vec![format!("{}/{}", self.vendor, self.alias)]
    }

    fn register(&self, connector: &mut Connector) -> Result<(), ProviderError> {
        if self.targets.is_empty() {
            return Err(ProviderError::EmptyFailoverTargets {
                vendor: self.vendor.clone(),
            });
        }
        let parsed: Vec<(String, String)> = self
            .targets
            .iter()
            .map(|t| {
                let (v, m) = t
                    .split_once('/')
                    .filter(|(v, m)| !v.is_empty() && !m.is_empty())
                    .ok_or_else(|| ProviderError::MalformedTarget { target: t.clone() })?;
                Ok((v.to_owned(), m.to_owned()))
            })
            .collect::<Result<_, ProviderError>>()?;

        let id = ProviderId::declare(&self.vendor).map_err(|e| ProviderError::InvalidVendor {
            vendor: self.vendor.clone(),
            reason: e.to_string(),
        })?;
        let mut spec = ModelSpec::new(id, self.alias.clone()).with_tools(true);
        if let Some(w) = self.context_window {
            spec = spec.with_context_window(w);
        }
        connector.catalog_mut().insert(spec);

        // Capture any already-registered trait-object providers (`Arc<dyn Provide>`)
        // for custom vendors so failover works across both custom and built-in vendors.
        let delegates: Vec<(ProviderId, String, Option<Arc<dyn Provide>>)> = parsed
            .into_iter()
            .filter_map(|(v, m)| {
                let pid = ProviderId::declare(&v).ok()?;
                let custom = connector.provider(pid);
                Some((pid, m, custom))
            })
            .collect();

        connector.provide(
            id,
            move |spec: &ModelSpec, catalog: &Catalog, transport: &Transport| -> Result<ErasedHandler, ConnectError> {
                let mut last_err = None;
                for (pid, model_id, custom) in &delegates {
                    let target_spec = ModelSpec::new(*pid, model_id.clone()).with_tools(spec.tools);
                    let attempt = match custom {
                        Some(provider) => provider.handler(&target_spec, catalog, transport),
                        None => ConnectOptions::new().handler(&target_spec, catalog, transport),
                    };
                    match attempt {
                        Ok(handler) => return Ok(handler),
                        Err(err) => last_err = Some(err),
                    }
                }
                Err(last_err.unwrap_or_else(|| {
                    ConnectError::Provider("no reachable failover target".to_owned())
                }))
            },
        );
        Ok(())
    }
}

/// Deserialized `[forge_providers]` configuration table in `settings.toml`.
#[derive(Resource, Debug, Clone, Deserialize, Default)]
pub struct ProviderSettings {
    #[serde(default)]
    pub endpoint: Vec<EndpointBackend>,
    #[serde(default)]
    pub failover: Vec<FailoverBackend>,
}

impl ProviderSettings {
    /// Materializes configured backends as `Arc<dyn ProviderBackend>` trait objects.
    pub fn into_backends(&self) -> Vec<Arc<dyn ProviderBackend>> {
        let mut out: Vec<Arc<dyn ProviderBackend>> = Vec::with_capacity(
            self.endpoint.len() + self.failover.len(),
        );
        for ep in &self.endpoint {
            out.push(Arc::new(ep.clone()));
        }
        for fo in &self.failover {
            out.push(Arc::new(fo.clone()));
        }
        out
    }
}

/// Hot-reloadable Bevy plugin that registers custom trait-object model
/// providers into `ResMut<Models>` and exposes `/providers`.
#[derive(Default)]
pub struct ProvidersPlugin;

impl Plugin for ProvidersPlugin {
    fn build(&self, app: &mut App) {
        app.add_setting::<ProviderSettings>("forge_providers");
        app.init_resource::<Models>();
        app.init_resource::<ProviderRegistry>();

        let backends = app.world().resource::<ProviderSettings>().into_backends();
        let mut registry = ProviderRegistry::new();
        {
            let mut models = app.world_mut().resource_mut::<Models>();
            for backend in backends {
                if let Err(err) = registry.register(backend, &mut models.0) {
                    eprintln!("forge_providers: {err}");
                }
            }
        }
        app.insert_resource(registry);
        app.add_command(
            "providers",
            "List trait-object model providers registered by forge",
            list_providers_cmd,
        );
    }
}

fn list_providers_cmd(
    In(args): In<NoArgs>,
    registry: Res<ProviderRegistry>,
    models: Res<Models>,
    mut notices: MessageWriter<Notice>,
) {
    if registry.backends().is_empty() {
        notices.write(Notice::info(
            args.agent,
            "No custom [forge_providers] configured; using Rig's built-in provider catalog.",
        ));
        return;
    }
    let mut lines = vec![format!(
        "Registered forge provider backends ({}):",
        registry.backends().len()
    )];
    for backend in registry.backends() {
        let statuses: Vec<String> = backend
            .declared_models()
            .into_iter()
            .map(|m| {
                let ok = models.connect(&m).is_ok();
                format!("{m} ({})", if ok { "ready" } else { "missing-key" })
            })
            .collect();
        lines.push(format!("  - {} => {}", backend.summary(), statuses.join(", ")));
    }
    notices.write(Notice::info(args.agent, lines.join("\n")));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_and_connects_declared_endpoint_vendor() {
        let settings: ProviderSettings = serde_json::from_str(
            r#"{
                "endpoint": [{
                    "vendor": "acme",
                    "base_url": "http://127.0.0.1:11434/v1",
                    "format": "openai",
                    "models": [{"id": "qwen3-coder", "context_window": 128000}]
                }]
            }"#,
        )
        .unwrap();

        let mut connector = Connector::default();
        let mut registry = ProviderRegistry::new();
        for backend in settings.into_backends() {
            registry.register(backend, &mut connector).unwrap();
        }
        let id = ProviderId::declare("acme").unwrap();
        assert!(connector.is_provided(id));
        assert!(connector.connect("acme/qwen3-coder").is_ok());
        assert_eq!(registry.backends().len(), 1);
    }

    #[test]
    fn key_env_missing_returns_missing_key_until_failover_rescues() {
        let settings: ProviderSettings = serde_json::from_str(
            r#"{
                "endpoint": [
                    {
                        "vendor": "cloud_gated",
                        "base_url": "https://api.example.invalid/v1",
                        "key_env": "FORGE_NONEXISTENT_API_KEY_TEST_999",
                        "format": "anthropic",
                        "models": [{"id": "sonnet"}]
                    },
                    {
                        "vendor": "local_ollama",
                        "base_url": "http://127.0.0.1:11434/v1",
                        "format": "openai",
                        "models": [{"id": "qwen3-coder"}]
                    }
                ],
                "failover": [
                    {
                        "vendor": "smart",
                        "alias": "coder",
                        "targets": ["cloud_gated/sonnet", "local_ollama/qwen3-coder"],
                        "context_window": 128000
                    }
                ]
            }"#,
        )
        .unwrap();

        let mut connector = Connector::default();
        let mut registry = ProviderRegistry::new();
        for backend in settings.into_backends() {
            registry.register(backend, &mut connector).unwrap();
        }

        // Gated primary fails without the env var:
        assert!(connector.connect("cloud_gated/sonnet").is_err());
        // Failover trait-object provider transparently falls back to local_ollama/qwen3-coder:
        assert!(connector.connect("smart/coder").is_ok());
    }
}
