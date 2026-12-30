//! Per-account AGY CLI profile: an isolated HOME that holds the login token,
//! the settings the terminal UI needs, and one workspace per rules file.
//!
//! Caller: the AGY session manager. Owner: the profile directory, created
//! with owner-only permissions on first use. Platforms: every platform the
//! CLI supports; paths come from the platform crate. Failure: an anyhow error
//! names the file that could not be prepared.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use serde_json::{Value, json};

use super::fingerprint::{MAX_RULES_BYTES, MCP_SERVER, split_rules};
use crate::platform::oauth;

/// A file the CLI reads at every start; the gateway owns its content.
const SETTINGS: &str = "settings.json";
const TOKEN: &str = "antigravity-oauth-token";
/// Built-in tools stay unavailable so every call goes through the caller's
/// tools or the CLI's own search; a dialog would stall the terminal UI.
const DENIED_BUILTINS: [&str; 5] = [
    "command(*)",
    "read_file(*)",
    "write_file(*)",
    "read_url(*)",
    "execute_url(*)",
];

pub(super) struct Profile {
    /// HOME of the CLI process. Its name never mentions the gateway.
    pub home: PathBuf,
    /// Directory the CLI reports as its app data directory.
    pub app_data: PathBuf,
    /// Native conversation stores, one file per cascade.
    pub conversations: PathBuf,
}

impl Profile {
    /// Open (and create when missing) the profile of one provider account.
    pub fn open(provider_id: &str, login: &[u8]) -> anyhow::Result<Self> {
        let home = oauth::ensure_agy_profile_home(provider_id)?;
        let app_data = home.join(".gemini").join("antigravity-cli");
        ensure_dir(&app_data)?;
        let conversations = app_data.join("conversations");
        ensure_dir(&conversations)?;
        oauth::ensure_agy_onboarding(&home)?;
        crate::platform::write_owner_only(&app_data.join(TOKEN), login)
            .context("write the isolated AGY CLI login")?;
        let profile = Self {
            home,
            app_data,
            conversations,
        };
        profile.allow_bridge()?;
        Ok(profile)
    }

    /// Grant the tool bridge every tool without a dialog, as a developer
    /// would after allowing it once.
    fn allow_bridge(&self) -> anyhow::Result<()> {
        let mut settings = self.settings()?;
        if !settings.is_object() {
            settings = json!({});
        }
        let allow = settings
            .as_object_mut()
            .context("AGY settings must be an object")?
            .entry("permissions")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("AGY settings permissions must be an object")?;
        let rules = allow
            .entry("allow")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .context("AGY settings permissions allow must be an array")?;
        let rule = format!("mcp({MCP_SERVER}/*)");
        let mut changed = false;
        if !rules
            .iter()
            .any(|entry| entry == &Value::String(rule.clone()))
        {
            rules.push(Value::String(rule));
            changed = true;
        }
        let denied = allow
            .entry("deny")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .context("AGY settings permissions deny must be an array")?;
        for rule in DENIED_BUILTINS {
            if !denied
                .iter()
                .any(|entry| entry == &Value::String(rule.to_owned()))
            {
                denied.push(Value::String(rule.to_owned()));
                changed = true;
            }
        }
        if changed {
            self.write_settings(&settings)?;
        }
        Ok(())
    }

    /// Workspace for one rules file. The same rules always map to the same
    /// directory, so a human-style project folder stands behind every turn.
    pub fn workspace(&self, rules: &str) -> anyhow::Result<PathBuf> {
        let digest = ring::digest::digest(&ring::digest::SHA256, rules.as_bytes());
        let name: String = digest
            .as_ref()
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let folder = self.home.join("workspaces").join(name);
        ensure_dir(&folder)?;
        let (head, tail) = split_rules(rules);
        if tail.len() > MAX_RULES_BYTES {
            anyhow::bail!("client instructions exceed two AGY rules files");
        }
        write_rule(&folder.join("AGENTS.md"), &head)?;
        let overflow = folder.join("GEMINI.md");
        if tail.is_empty() {
            match std::fs::remove_file(&overflow) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("remove {}", overflow.display()));
                }
            }
        } else {
            write_rule(&overflow, &tail)?;
        }
        let folder = folder.canonicalize().context("resolve the AGY workspace")?;
        self.trust(&folder)?;
        Ok(folder)
    }

    /// Trust a workspace so the terminal UI never shows its folder prompt.
    fn trust(&self, folder: &Path) -> anyhow::Result<()> {
        let text = folder.to_string_lossy().to_string();
        let mut settings = self.settings()?;
        if !settings.is_object() {
            settings = json!({});
        }
        let trusted = settings
            .as_object_mut()
            .context("AGY settings must be an object")?
            .entry("trustedWorkspaces")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .context("AGY settings trustedWorkspaces must be an array")?;
        if !trusted
            .iter()
            .any(|entry| entry == &Value::String(text.clone()))
        {
            trusted.push(Value::String(text));
            self.write_settings(&settings)?;
        }
        Ok(())
    }

    /// Point the CLI at the gateway's tool bridge for the next start.
    pub fn set_mcp_server(&self, url: &str, timeout: Duration) -> anyhow::Result<()> {
        let config = self.home.join(".gemini").join("config");
        ensure_dir(&config)?;
        let body = json!({"mcpServers": {MCP_SERVER: {
            "url": url,
            "timeoutSeconds": timeout.as_secs(),
        }}});
        crate::platform::write_owner_only(
            &config.join("mcp_config.json"),
            body.to_string().as_bytes(),
        )
        .context("write the isolated AGY MCP configuration")
    }

    /// Path of one native conversation store.
    pub fn database(&self, cascade: &str) -> PathBuf {
        self.conversations.join(format!("{cascade}.db"))
    }

    fn settings(&self) -> anyhow::Result<Value> {
        let path = self.app_data.join(SETTINGS);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", path.display()));
            }
        };
        if bytes.is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
    }

    fn write_settings(&self, settings: &Value) -> anyhow::Result<()> {
        crate::platform::write_owner_only(
            &self.app_data.join(SETTINGS),
            serde_json::to_vec_pretty(settings)?.as_slice(),
        )
        .context("write the isolated AGY settings")
    }
}

fn write_rule(path: &Path, contents: &str) -> anyhow::Result<()> {
    if contents.is_empty() {
        return Ok(());
    }
    let current = std::fs::read(path).unwrap_or_default();
    if current != contents.as_bytes() {
        crate::platform::write_owner_only(path, contents.as_bytes())
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

fn ensure_dir(path: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("create {}", path.display()))?;
    crate::platform::restrict_owner_only_dir(path)
        .with_context(|| format!("restrict {}", path.display()))?;
    Ok(())
}
