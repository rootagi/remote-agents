pub use ra_config::{
    InMemorySecretVault, KEYRING_SERVICE, OsKeyringVault, ProviderSpec, SecretVault,
    SecretVaultError, known_providers, resolve_provider_spec,
};
use secrecy::SecretString;
use serde::Serialize;
use std::io::{IsTerminal, Read};

#[derive(Debug, Serialize)]
pub struct SecretStatusEntry {
    pub provider: String,
    pub env_var: String,
    pub stored_in_keyring: bool,
}

/// Handle `remote-agents secret set|status|delete` without ever accepting secrets via CLI argv.
pub fn run_secret_command(
    vault: &dyn SecretVault,
    action: crate::cli::SecretAction,
    json_mode: bool,
) -> anyhow::Result<()> {
    match action {
        crate::cli::SecretAction::Set { provider } => {
            let secret = if std::io::stdin().is_terminal() {
                rpassword::prompt_password(format!("Enter API key for `{provider}`: "))?
            } else {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            };
            vault.set_secret(&provider, SecretString::from(secret))?;
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "provider": provider,
                        "status": "stored"
                    }))?
                );
            } else {
                println!("Stored API key for `{provider}` in local OS keyring.");
            }
        }
        crate::cli::SecretAction::Status { provider } => {
            let mut statuses = Vec::new();
            if let Some(p) = provider {
                let stored = vault.has_secret(&p)?;
                let env_var = resolve_provider_spec(&p)
                    .map(|s| s.api_key_env.to_string())
                    .unwrap_or_else(|| "API_KEY".into());
                statuses.push(SecretStatusEntry {
                    provider: p,
                    env_var,
                    stored_in_keyring: stored,
                });
            } else {
                for spec in known_providers() {
                    let stored = vault.has_secret(spec.id).unwrap_or(false);
                    statuses.push(SecretStatusEntry {
                        provider: spec.id.to_string(),
                        env_var: spec.api_key_env.to_string(),
                        stored_in_keyring: stored,
                    });
                }
            }
            if json_mode {
                println!("{}", serde_json::to_string_pretty(&statuses)?);
            } else {
                for st in statuses {
                    let label = if st.stored_in_keyring { "set" } else { "unset" };
                    println!("{:<12}  {:<18}  {}", st.provider, st.env_var, label);
                }
            }
        }
        crate::cli::SecretAction::Delete { provider } => {
            let removed = vault.delete_secret(&provider)?;
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "provider": provider,
                        "deleted": removed
                    }))?
                );
            } else if removed {
                println!("Removed API key for `{provider}` from local OS keyring.");
            } else {
                println!("No stored API key found for `{provider}`.");
            }
        }
    }
    Ok(())
}
