pub mod agents;
pub mod config;
pub mod paths;
pub mod secrets;

pub use agents::{
    AgentCatalogEntry, IntegrationKind, RegistryAgent, RegistryBinaryTarget, RegistryDistribution,
    RegistryManifest, RegistryNpxDist, builtin_agents, canonical_agent_id, parse_registry_manifest,
    resolve_agent,
};
pub use config::{
    AgentOverrideConfig, AppConfig, ConfigError, DaemonConfig, DefaultsConfig, HostConfig,
    LocalContext, ProjectConfig, ResolvedRunTarget, SshConfig, StrictHostKeyChecking,
    resolve_run_target,
};
pub use paths::{AppPaths, ensure_private_dir, remote_daemon_bin_path};
pub use secrets::{
    InMemorySecretVault, KEYRING_SERVICE, OsKeyringVault, ProviderSpec, SecretVault,
    SecretVaultError, known_providers, resolve_provider_spec,
};
