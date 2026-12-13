pub mod agents;
pub mod config;
pub mod local_identity;
pub mod paths;
pub mod secrets;

pub use agents::{
    AgentCatalogEntry, IntegrationKind, RegistryAgent, RegistryBinaryTarget, RegistryDistribution,
    RegistryManifest, RegistryNpxDist, TeleportAgentProfile, TeleportShadowConfigKind,
    TeleportSupportLevel, builtin_agents, canonical_agent_id, parse_registry_manifest,
    resolve_agent,
};
pub use config::{
    AgentOverrideConfig, AppConfig, ConfigError, DaemonConfig, DefaultsConfig, ExecutionMode,
    HostConfig, LocalContext, ProjectConfig, ResolvedRunTarget, SshConfig, StrictHostKeyChecking,
    resolve_run_target,
};
pub use local_identity::{
    LocalIdentityBundle, apply_refreshed_identity_files, apply_refreshed_identity_files_default,
    discover_local_identity, discover_local_identity_with, validate_ephemeral_rel_path,
};
pub use paths::{AppPaths, ensure_private_dir, remote_daemon_bin_path};
#[cfg(feature = "local-keyring")]
pub use secrets::OsKeyringVault;
pub use secrets::{
    InMemorySecretVault, KEYRING_SERVICE, ProviderSpec, SecretVault, SecretVaultError,
    known_providers, resolve_provider_spec,
};
