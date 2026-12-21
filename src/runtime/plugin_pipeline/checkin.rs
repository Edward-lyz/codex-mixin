//! The formal gateway runs this lane independently of request traffic.
use std::{collections::BTreeMap, fs, path::Path, sync::Weak, time::Duration};

use anyhow::Context;
use serde_json::{Value, json};

use super::SharedState;
use crate::plugin_host::{
    LoadedPlugin, SHARED_SIDECAR_POOL,
    account_checkins::{
        Controls, Entry, Notice, Outcome, PriorAttempt, SignInState, controls_path, day_and_gate,
        ledger_path, read, write,
    },
    effective_settings, load_plugin_secrets, now_ms,
    store::{checkin_account_ref, credential_snapshot, load_state, try_lock_checkin},
};

const CHECKIN_SCAN: Duration = Duration::from_secs(5);
const CHECKIN_TIMEOUT: Duration = Duration::from_secs(20);
const ACTIVATION_RECHECK: Duration = Duration::from_secs(1);
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_MS: u64 = 5 * 60 * 1000;
const EXPIRING_MS: u64 = 24 * 60 * 60 * 1000;
struct Attempt {
    key: String,
    account_ref: String,
    day: String,
    refresh_reason: Option<&'static str>,
    _lease: fs::File,
}

struct AccountWork {
    attempt: Option<Attempt>,
    notices: Vec<(String, Notice)>,
}

pub(super) async fn keep_accounts(shared: Weak<SharedState>) {
    let mut ticks = tokio::time::interval(CHECKIN_SCAN);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        let Some(shared) = shared.upgrade() else {
            break;
        };
        let root = shared.root.clone();
        let plugins = shared.current_snapshot();
        drop(shared);
        let hooks: Vec<_> = plugins
            .enabled_plugins
            .values()
            .filter(|p| accepts(p, "gateway.on_sign_in@1"))
            .cloned()
            .collect();
        for plugin in plugins.enabled_plugins.values() {
            let auto = accepts(plugin, "auth.checkin@1")
                && effective_settings(&plugin.manifest, &plugin.record.settings)
                    .get("auto_checkin")
                    .and_then(Value::as_bool)
                    == Some(true);
            if !auto && (hooks.is_empty() || !accepts(plugin, "auth.browser@1")) {
                continue;
            }
            if account_round(&root, plugin, &hooks, auto).await.is_err() {
                tracing::debug!(plugin_id = %plugin.manifest.id, "plugin account maintenance unavailable");
            }
        }
    }
}

fn accepts(plugin: &LoadedPlugin, capability: &str) -> bool {
    plugin
        .activation()
        .is_ok_and(|a| a.api.minor >= 1 && a.accepted.contains(capability))
}

async fn account_round(
    root: &Path,
    plugin: &LoadedPlugin,
    hooks: &[LoadedPlugin],
    auto: bool,
) -> anyhow::Result<()> {
    let provider = plugin
        .manifest
        .capabilities
        .provider
        .as_ref()
        .context("account provider required")?;
    let primary = provider
        .credential_purpose
        .as_deref()
        .map(|purpose| plugin.credential_key(purpose))
        .transpose()?;
    let (work_root, work_plugin, work_primary) =
        (root.to_path_buf(), plugin.clone(), primary.clone());
    let with_hooks = !hooks.is_empty();
    let AccountWork { attempt, notices } = tokio::task::spawn_blocking(move || {
        prepare(
            &work_root,
            &work_plugin,
            work_primary.as_deref(),
            auto,
            with_hooks,
        )
    })
    .await??;
    notify(root, hooks, &provider.provider_id, notices).await;
    let Some(attempt) = attempt else {
        return Ok(());
    };
    if let Some(reason) = attempt.refresh_reason
        && SHARED_SIDECAR_POOL
            .refresh_checkin_credential(root, plugin, &attempt.key, &attempt.account_ref, reason)
            .await
            .is_err()
    {
        return finish_round(
            root,
            plugin,
            hooks,
            attempt,
            Outcome::CredentialExpired,
            None,
            None,
        )
        .await;
    }
    let result = tokio::select! {
        result = SHARED_SIDECAR_POOL.call_plugin_with_timeout(
            root,
            plugin,
            "auth.checkin",
            json!({
                "purpose": attempt.key,
                "account_ref": attempt.account_ref,
                "day": attempt.day,
                "operation_id": format!("{}:{}", attempt.account_ref, attempt.day),
            }),
            CHECKIN_TIMEOUT,
        ) => result,
        () = wait_until_stale(root, plugin, &attempt) => return Ok(()),
    };
    let result = result.unwrap_or_default();
    let outcome = serde_json::from_value(result["outcome"].clone())
        .ok()
        .unwrap_or(Outcome::Failed);
    let credit = result["credit"].as_f64().filter(|value| *value >= 0.0);
    let streak = result["streak"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok());
    finish_round(root, plugin, hooks, attempt, outcome, credit, streak).await
}

async fn wait_until_stale(root: &Path, plugin: &LoadedPlugin, attempt: &Attempt) {
    loop {
        tokio::time::sleep(ACTIVATION_RECHECK).await;
        let (root, plugin, account_ref, key) = (
            root.to_path_buf(),
            plugin.clone(),
            attempt.account_ref.clone(),
            attempt.key.clone(),
        );
        let current = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            plugin.check_current(&root)?;
            let snapshot = credential_snapshot(&root, &plugin.manifest.id, &key)?;
            anyhow::ensure!(
                account_ref == checkin_account_ref(&plugin.manifest.id, &key, &snapshot)
                    && provider_enabled(&plugin)?,
                "check-in account or provider changed"
            );
            let controls: Controls = read(&controls_path(&root, &plugin.manifest.id))?;
            anyhow::ensure!(
                !controls.disabled_accounts.contains(&account_ref)
                    && day_and_gate(now_ms(), &controls)?.1,
                "check-in paused"
            );
            Ok(())
        })
        .await
        .is_ok_and(|result| result.is_ok());
        if !current {
            return;
        }
    }
}

async fn finish_round(
    root: &Path,
    plugin: &LoadedPlugin,
    hooks: &[LoadedPlugin],
    attempt: Attempt,
    outcome: Outcome,
    credit: Option<f64>,
    streak: Option<u32>,
) -> anyhow::Result<()> {
    let (work_root, work_plugin) = (root.to_path_buf(), plugin.clone());
    let with_hooks = !hooks.is_empty();
    let notices = tokio::task::spawn_blocking(move || {
        finish(
            &work_root,
            &work_plugin,
            attempt,
            outcome,
            credit,
            streak,
            with_hooks,
        )
    })
    .await??;
    let provider = plugin
        .manifest
        .capabilities
        .provider
        .as_ref()
        .context("account provider required")?;
    notify(root, hooks, &provider.provider_id, notices).await;
    Ok(())
}

async fn notify(
    root: &Path,
    hooks: &[LoadedPlugin],
    provider: &str,
    events: Vec<(String, Notice)>,
) {
    for (account, notice) in events {
        for hook in hooks {
            let input = json!({"provider_id": provider, "account_ref": account,
                "state": notice.state, "expires_at_ms": notice.expires_at_ms});
            if SHARED_SIDECAR_POOL
                .call_plugin_with_timeout(root, hook, "gateway.on_sign_in", input, SIGN_IN_TIMEOUT)
                .await
                .is_err()
            {
                tracing::debug!(plugin_id = %hook.manifest.id, "plugin sign-in event unavailable");
            }
        }
    }
}

fn prepare(
    root: &Path,
    plugin: &LoadedPlugin,
    primary: Option<&str>,
    auto: bool,
    with_hooks: bool,
) -> anyhow::Result<AccountWork> {
    let id = &plugin.manifest.id;
    let Some(lease) = try_lock_checkin(root, id)? else {
        return Ok(AccountWork {
            attempt: None,
            notices: Vec::new(),
        });
    };
    let _guard = plugin.effect_guard(root)?;
    current_settings(root, plugin)?;
    let auto = auto && provider_enabled(plugin)?;
    let secrets = load_plugin_secrets(root, id)?;
    let mut keys = plugin.credential_keys("auth.checkin")?;
    let configured = |key: &str| {
        secrets
            .get(key)
            .is_some_and(|value| !value.trim().is_empty())
    };
    let chosen = primary
        .filter(|key| keys.contains(*key) && configured(key))
        .map(str::to_owned)
        .or_else(|| keys.iter().find(|key| configured(key)).cloned());
    keys.extend(primary.map(str::to_owned));
    let controls: Controls = read(&controls_path(root, id))?;
    let mut entries: BTreeMap<String, Entry> = read(&ledger_path(root, id))?;
    let now = now_ms();
    let (day, gate_open) = day_and_gate(now, &controls)?;
    let mut notices = Vec::new();
    let mut attempt = None;
    let mut changed = false;
    for key in keys {
        let snapshot = credential_snapshot(root, id, &key)?;
        let before = entries.get(&key);
        if !configured(&key) && before.is_none() {
            continue;
        }
        let entry = entries.entry(key.clone()).or_default();
        let expiry = snapshot.expires_at_ms;
        if configured(&key) {
            let account_ref = checkin_account_ref(id, &key, &snapshot);
            if account_ref != entry.account_ref {
                let previous = entry.other_profiles.remove(&account_ref);
                if !entry.account_ref.is_empty() && !entry.day.is_empty() {
                    let prior = PriorAttempt {
                        day: std::mem::take(&mut entry.day),
                        outcome: entry.outcome.take(),
                        retry_at_ms: entry.retry_at_ms,
                        notice: entry.notice.take(),
                        credit: entry.credit.take(),
                        streak: entry.streak.take(),
                    };
                    let old = std::mem::replace(&mut entry.account_ref, account_ref);
                    entry.other_profiles.insert(old, prior);
                } else {
                    entry.account_ref = account_ref;
                }
                if let Some(previous) = previous {
                    entry.day = previous.day;
                    entry.outcome = previous.outcome;
                    entry.retry_at_ms = previous.retry_at_ms;
                    entry.notice = previous.notice;
                    entry.credit = previous.credit;
                    entry.streak = previous.streak;
                } else {
                    entry.notice = None;
                }
                changed = true;
            }
        }
        let expired = expiry.is_some_and(|expiry| expiry <= now);
        let missing = !configured(&key);
        let observed =
            if missing || expired || matches!(entry.outcome, Some(Outcome::CredentialExpired)) {
                Some(Notice {
                    state: SignInState::SignedOut,
                    expires_at_ms: expiry,
                })
            } else if expiry.is_some_and(|expiry| expiry <= now.saturating_add(EXPIRING_MS)) {
                Some(Notice {
                    state: SignInState::Ending,
                    expires_at_ms: expiry,
                })
            } else {
                None
            };
        if with_hooks
            && (observed.is_some()
                || entry
                    .notice
                    .is_none_or(|notice| notice.state != SignInState::SignedOut))
        {
            changed |= record_notice(entry, observed, &mut notices);
        }
        if auto
            && gate_open
            && !controls.disabled_accounts.contains(&entry.account_ref)
            && chosen.as_ref() == Some(&key)
        {
            let before = entry.other_profiles.len();
            entry
                .other_profiles
                .retain(|_, previous| previous.day == day);
            changed |= entry.other_profiles.len() != before;
            let day_changed = entry.day != day;
            if day_changed
                || (!entry.outcome.is_some_and(Outcome::settled) && now >= entry.retry_at_ms)
            {
                entry.day.clone_from(&day);
                entry.retry_at_ms = now.saturating_add(RETRY_MS);
                if day_changed && entry.outcome.is_some_and(Outcome::settled) {
                    entry.outcome = None;
                }
                changed = true;
                let rejected = matches!(entry.outcome, Some(Outcome::CredentialExpired));
                let can_refresh = (expired || rejected)
                    && accepts(plugin, "auth.refresh@1")
                    && plugin.credential_keys("auth.refresh")?.contains(&key);
                if !expired || can_refresh {
                    let refresh_reason = can_refresh.then_some(if rejected {
                        "auth_rejected"
                    } else {
                        "expiring"
                    });
                    attempt = Some((key, entry.account_ref.clone(), day.clone(), refresh_reason));
                }
            }
        }
    }
    if changed {
        write(&ledger_path(root, id), &entries)?;
    }
    Ok(AccountWork {
        attempt: attempt.map(|(key, account_ref, day, refresh_reason)| Attempt {
            key,
            account_ref,
            day,
            refresh_reason,
            _lease: lease,
        }),
        notices,
    })
}

fn provider_enabled(plugin: &LoadedPlugin) -> anyhow::Result<bool> {
    let Some(provider_id) = plugin.record.mixin_provider_id.as_deref() else {
        return Ok(false);
    };
    Ok(
        crate::config::load_stored_config_read_only()?.is_some_and(|config| {
            config.providers.iter().any(|provider| {
                provider.id == provider_id
                    && provider.enabled
                    && provider.native_plugin_id.as_deref() == Some(&plugin.manifest.id)
            })
        }),
    )
}

fn finish(
    root: &Path,
    plugin: &LoadedPlugin,
    attempt: Attempt,
    outcome: Outcome,
    credit: Option<f64>,
    streak: Option<u32>,
    with_hooks: bool,
) -> anyhow::Result<Vec<(String, Notice)>> {
    let _guard = plugin.effect_guard(root)?;
    current_settings(root, plugin)?;
    let id = &plugin.manifest.id;
    let snapshot = credential_snapshot(root, id, &attempt.key)?;
    anyhow::ensure!(
        attempt.account_ref == checkin_account_ref(id, &attempt.key, &snapshot),
        "check-in account changed during operation"
    );
    let mut entries: BTreeMap<String, Entry> = read(&ledger_path(root, id))?;
    let entry = entries
        .get_mut(&attempt.key)
        .context("missing check-in state")?;
    entry.outcome = Some(outcome);
    entry.credit = credit;
    entry.streak = streak;
    let mut notices = Vec::new();
    if with_hooks && matches!(outcome, Outcome::CredentialExpired) {
        let notice = Notice {
            state: SignInState::SignedOut,
            expires_at_ms: snapshot.expires_at_ms,
        };
        record_notice(entry, Some(notice), &mut notices);
    } else if !matches!(outcome, Outcome::Failed | Outcome::Busy)
        && entry
            .notice
            .is_some_and(|n| n.state == SignInState::SignedOut)
    {
        entry.notice = None;
    }
    write(&ledger_path(root, id), &entries)?;
    Ok(notices)
}

fn record_notice(
    entry: &mut Entry,
    observed: Option<Notice>,
    notices: &mut Vec<(String, Notice)>,
) -> bool {
    if entry.notice == observed
        || matches!((entry.notice, observed), (Some(old), Some(new))
        if old.state == SignInState::SignedOut && new.state == SignInState::SignedOut)
    {
        return false;
    }
    entry.notice = observed;
    if let Some(notice) = observed {
        notices.push((entry.account_ref.clone(), notice));
    }
    true
}

fn current_settings(root: &Path, plugin: &LoadedPlugin) -> anyhow::Result<()> {
    anyhow::ensure!(
        load_state(root)?
            .plugins
            .get(&plugin.manifest.id)
            .is_some_and(|record| record.settings == plugin.record.settings),
        "check-in settings changed"
    );
    Ok(())
}
