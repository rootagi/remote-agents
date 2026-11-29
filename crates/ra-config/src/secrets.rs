use ra_proto::BrokerLlmApi;
use secrecy::{ExposeSecret, SecretString};
use std::collections::BTreeMap;
use std::sync::Mutex;
use zeroize::Zeroizing;

/// Service name used for OS keyring storage.
pub const KEYRING_SERVICE: &str = "remote-agents";

/// Metadata describing an LLM provider supported by the Model B local broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderSpec {
    pub id: &'static str,
    pub api_type: BrokerLlmApi,
    pub default_upstream_url: &'static str,
    pub api_key_env: &'static str,
    pub base_url_env: &'static str,
}

static PROVIDERS: &[ProviderSpec] = &[
    ProviderSpec {
        id: "openai",
        api_type: BrokerLlmApi::OpenAi,
        default_upstream_url: BrokerLlmApi::OpenAi.default_upstream_url(),
        api_key_env: BrokerLlmApi::OpenAi.api_key_env(),
        base_url_env: BrokerLlmApi::OpenAi.base_url_env(),
    },
    ProviderSpec {
        id: "anthropic",
        api_type: BrokerLlmApi::Anthropic,
        default_upstream_url: BrokerLlmApi::Anthropic.default_upstream_url(),
        api_key_env: BrokerLlmApi::Anthropic.api_key_env(),
        base_url_env: BrokerLlmApi::Anthropic.base_url_env(),
    },
    ProviderSpec {
        id: "gemini",
        api_type: BrokerLlmApi::Gemini,
        default_upstream_url: BrokerLlmApi::Gemini.default_upstream_url(),
        api_key_env: BrokerLlmApi::Gemini.api_key_env(),
        base_url_env: BrokerLlmApi::Gemini.base_url_env(),
    },
];

/// Return all built-in Model B broker provider specifications.
#[must_use]
pub fn known_providers() -> &'static [ProviderSpec] {
    PROVIDERS
}

/// Resolve a provider name or alias (`codex` -> `openai`, `claude` -> `anthropic`, `antigravity` -> `gemini`).
#[must_use]
pub fn resolve_provider_spec(name: &str) -> Option<ProviderSpec> {
    let lower = name.trim().to_ascii_lowercase();
    let normalized = match lower.as_str() {
        "openai" | "codex" | "codex-acp" | "codex-cli" => "openai",
        "anthropic" | "claude" | "claude-acp" | "claude-code" | "claude-agent-acp" => "anthropic",
        "gemini" | "gemini-cli" | "google" | "antigravity" | "agy" => "gemini",
        other => other,
    };
    known_providers()
        .iter()
        .find(|p| p.id == normalized)
        .copied()
}

/// Errors returned by local secret vault implementations.
#[derive(Debug, thiserror::Error)]
pub enum SecretVaultError {
    #[error("OS keyring operation failed for provider `{provider}`: {message}")]
    Keyring { provider: String, message: String },
    #[error("unknown provider `{0}` (supported: openai, anthropic, gemini)")]
    UnknownProvider(String),
    #[error("empty secret value is not allowed")]
    EmptySecret,
}

/// Trait abstracting local credential storage so production uses the OS keyring
/// and tests can run deterministically without a D-Bus Secret Service daemon.
pub trait SecretVault: Send + Sync {
    fn set_secret(&self, provider: &str, secret: SecretString) -> Result<(), SecretVaultError>;
    fn get_secret(&self, provider: &str) -> Result<Option<SecretString>, SecretVaultError>;
    fn delete_secret(&self, provider: &str) -> Result<bool, SecretVaultError>;

    fn has_secret(&self, provider: &str) -> Result<bool, SecretVaultError> {
        Ok(self.get_secret(provider)?.is_some())
    }
}

/// Production secret vault backed by the host OS keyring (`Secret Service`, `Keychain`, `Credential Manager`).
#[cfg(feature = "local-keyring")]
#[derive(Debug, Default, Clone)]
pub struct OsKeyringVault {
    service: String,
}

#[cfg(feature = "local-keyring")]
impl OsKeyringVault {
    #[must_use]
    pub fn new() -> Self {
        Self {
            service: KEYRING_SERVICE.to_string(),
        }
    }

    fn entry(&self, provider: &str) -> Result<keyring::Entry, SecretVaultError> {
        let canonical = normalize_provider_key(provider)?;
        keyring::Entry::new(&self.service, &format!("provider:{canonical}")).map_err(|e| {
            SecretVaultError::Keyring {
                provider: canonical,
                message: e.to_string(),
            }
        })
    }
}

#[cfg(feature = "local-keyring")]
impl SecretVault for OsKeyringVault {
    fn set_secret(&self, provider: &str, secret: SecretString) -> Result<(), SecretVaultError> {
        let trimmed = secret.expose_secret().trim();
        if trimmed.is_empty() {
            return Err(SecretVaultError::EmptySecret);
        }
        let entry = self.entry(provider)?;
        entry
            .set_password(trimmed)
            .map_err(|e| SecretVaultError::Keyring {
                provider: provider.to_string(),
                message: e.to_string(),
            })
    }

    fn get_secret(&self, provider: &str) -> Result<Option<SecretString>, SecretVaultError> {
        let entry = self.entry(provider)?;
        match entry.get_password() {
            Ok(pw) => Ok(Some(SecretString::from(pw))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(SecretVaultError::Keyring {
                provider: provider.to_string(),
                message: err.to_string(),
            }),
        }
    }

    fn delete_secret(&self, provider: &str) -> Result<bool, SecretVaultError> {
        let entry = self.entry(provider)?;
        match entry.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(err) => Err(SecretVaultError::Keyring {
                provider: provider.to_string(),
                message: err.to_string(),
            }),
        }
    }
}

/// Thread-safe, zeroizing in-memory vault for headless CI and automated integration tests.
#[derive(Default)]
pub struct InMemorySecretVault {
    entries: Mutex<BTreeMap<String, Zeroizing<String>>>,
}

impl InMemorySecretVault {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for InMemorySecretVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.entries.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("InMemorySecretVault")
            .field("stored_count", &count)
            .finish()
    }
}

impl SecretVault for InMemorySecretVault {
    fn set_secret(&self, provider: &str, secret: SecretString) -> Result<(), SecretVaultError> {
        let canonical = normalize_provider_key(provider)?;
        let trimmed = secret.expose_secret().trim();
        if trimmed.is_empty() {
            return Err(SecretVaultError::EmptySecret);
        }
        self.entries
            .lock()
            .expect("vault lock")
            .insert(canonical, Zeroizing::new(trimmed.to_string()));
        Ok(())
    }

    fn get_secret(&self, provider: &str) -> Result<Option<SecretString>, SecretVaultError> {
        let canonical = normalize_provider_key(provider)?;
        Ok(self
            .entries
            .lock()
            .expect("vault lock")
            .get(&canonical)
            .map(|z| SecretString::from(z.as_str().to_string())))
    }

    fn delete_secret(&self, provider: &str) -> Result<bool, SecretVaultError> {
        let canonical = normalize_provider_key(provider)?;
        Ok(self
            .entries
            .lock()
            .expect("vault lock")
            .remove(&canonical)
            .is_some())
    }
}

fn normalize_provider_key(provider: &str) -> Result<String, SecretVaultError> {
    if let Some(spec) = resolve_provider_spec(provider) {
        return Ok(spec.id.to_string());
    }
    let trimmed = provider.trim().to_ascii_lowercase();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(SecretVaultError::UnknownProvider(provider.to_string()));
    }
    Ok(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_vault_stores_resolves_aliases_and_redacts_debug() {
        let vault = InMemorySecretVault::new();
        vault
            .set_secret(
                "codex",
                SecretString::from("sk-secret-value-123".to_string()),
            )
            .unwrap();
        assert!(vault.has_secret("openai").unwrap());
        let dbg = format!("{vault:?}");
        assert!(!dbg.contains("sk-secret-value-123"));
        let loaded = vault.get_secret("openai").unwrap().unwrap();
        assert_eq!(loaded.expose_secret(), "sk-secret-value-123");
        assert!(vault.delete_secret("openai").unwrap());
        assert!(!vault.has_secret("openai").unwrap());
    }
}
