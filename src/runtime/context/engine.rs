use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use super::checkpoint;
use super::fingerprint::fingerprint;
use super::guidance::{GUIDANCE, MIN_RANGE_CHARS, PendingTier};
use super::store::{SegmentRow, SessionUsage, Store, TurnSample};
use super::tools;
use super::types::{
    CompressibleRange, ContextStats, ContextStatus, DirectRef, Protection, SESSION_SEPARATOR,
    SegmentKind, SessionStats, SessionSummary, StatsTotals, Tier, TurnView, estimate_item_tokens,
    estimate_text_tokens, is_context_tool, session_display_name,
};

/// How long a turn waits for the live holder before it is refused.
///
/// Clients fire auxiliary requests (a session-title call) on the same session
/// identity as the main turn; those finish in seconds, so waiting keeps the
/// main turn alive instead of failing it. A real concurrent turn still fails
/// after this window rather than interleaving two views.
pub(crate) const LEASE_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Polling interval while the lease is held by another turn.
pub(crate) const LEASE_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// Upper bound on in-memory persona anchors. Without it a long-running gateway
/// keeps one instruction string per session forever; evicting only costs a
/// re-anchor (and a possible fork) on the next request for that session.
const MAX_SESSION_ANCHORS: usize = 256;

pub struct ContextEngine {
    store: Mutex<Store>,
    /// Bridge identity lookup to the OS lease without serializing unrelated turns.
    pub(crate) selecting_session: tokio::sync::RwLock<()>,
    lease_directory: PathBuf,
    settings: crate::config::ContextSettings,
    /// Instructions text that owns a raw session key, keyed by that key along
    /// with a monotonic last-use counter for LRU eviction at `MAX_SESSION_ANCHORS`.
    ///
    /// One client session id can carry several personas (a title request, an
    /// auto-review call). The first persona anchors the raw key; any other one
    /// forks onto its own key so it cannot take the main turn's lease or
    /// overwrite its view. Anchors live in memory: a restart re-anchors on the
    /// next arrival, and the continuation check migrates them back.
    anchors: Mutex<AnchorTable>,
}

#[derive(Default)]
struct AnchorTable {
    next_seq: u64,
    entries: HashMap<String, (String, u64)>,
}

/// The OS releases the session lock on drop, cancellation, or process exit.
pub struct Lease {
    _file: std::fs::File,
    _engine: std::sync::Arc<ContextEngine>,
}

#[derive(Clone, Debug)]
pub struct ToolExecution {
    pub content: String,
    pub revision: i64,
}

impl ContextEngine {
    pub fn open(settings: crate::config::ContextSettings, path: &Path) -> Result<Self> {
        settings.validate()?;
        let store = Store::open(path)?;
        let lease_directory = std::fs::canonicalize(path)
            .context("resolve context database for session locks")?
            .with_extension("locks");
        crate::platform::ensure_owner_only_dir(&lease_directory)?;
        Ok(Self {
            store: Mutex::new(store),
            selecting_session: tokio::sync::RwLock::new(()),
            lease_directory,
            settings,
            anchors: Mutex::new(AnchorTable::default()),
        })
    }

    pub fn settings(&self) -> &crate::config::ContextSettings {
        &self.settings
    }

    pub fn is_enabled(&self) -> bool {
        self.settings.enabled
    }

    pub(crate) fn legacy_input(&self, grant: &str, session: &str, id: &str) -> Result<Vec<Value>> {
        self.lock()?.legacy_input(grant, session, id)
    }

    pub fn tool_definitions(&self) -> Vec<Value> {
        // Only the built-in schemas are invariant. Each round still owns its
        // tools so provider-specific rewrites cannot affect later requests.
        static DEFINITIONS: LazyLock<Vec<Value>> = LazyLock::new(tools::tool_definitions);
        DEFINITIONS.clone()
    }

    /// Takes the lease when the session is free, without waiting.
    ///
    /// A `None` result means another turn holds the session. Request paths use
    /// [`Self::acquire_lease`] instead, so contention queues instead of
    /// failing the arriving turn.
    pub(crate) fn try_acquire_lease(
        self: &std::sync::Arc<Self>,
        session: &str,
    ) -> Result<Option<Lease>> {
        let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, session.as_bytes());
        // Keep the inode: unlinking a released lock file can let two open
        // handles lock different files for the same session. Names contain no
        // session text, and the files hold no archived content.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.lease_directory.join(format!("{id}.lock")))
            .context("open context session lock")?;
        crate::platform::set_owner_only_mode_on(&file)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).context("lock context session");
            }
        }
        Ok(Some(Lease {
            _file: file,
            _engine: std::sync::Arc::clone(self),
        }))
    }

    /// Takes the session lease for one turn, waiting for a live holder.
    ///
    /// A client may fire two requests on one session identity (a title call
    /// racing the main turn). The holder finishes in seconds, so the arriving
    /// turn waits; only a wait that runs out is refused.
    pub async fn acquire_lease(self: &std::sync::Arc<Self>, session: &str) -> Result<Lease> {
        self.acquire_lease_within(session, LEASE_WAIT_TIMEOUT).await
    }

    pub(crate) async fn acquire_lease_within(
        self: &std::sync::Arc<Self>,
        session: &str,
        wait: Duration,
    ) -> Result<Lease> {
        let deadline = Instant::now() + wait;
        loop {
            let engine = std::sync::Arc::clone(self);
            let session = session.to_owned();
            if let Some(lease) =
                tokio::task::spawn_blocking(move || engine.try_acquire_lease(&session))
                    .await
                    .context("join context session lock acquisition")??
            {
                return Ok(lease);
            }
            if Instant::now() >= deadline {
                bail!("context session is busy with another turn");
            }
            tokio::time::sleep(LEASE_RETRY_INTERVAL).await;
        }
    }

    /// Resolves the archive session for one request of a client session.
    ///
    /// Clients stamp one session id on every model request of a conversation,
    /// including auxiliary ones (session title, auto-review). Those carry a
    /// different instructions text and a fresh message line, so they must not
    /// share the main turn's lease, view or archived history. The first
    /// persona seen under `base` anchors it; another one forks to
    /// `<base><SEP>sub:<fingerprint>` unless it continues the archived chain
    /// (a model switch replays the same history and keeps the raw key).
    ///
    /// A longer replay can reclaim the raw key when its divergence does not
    /// discard a summary, allowing a main request to follow an auxiliary one
    /// that anchored an uncompressed archive first. After a restart, a
    /// divergent request that would discard a summary also forks before it
    /// can establish an anchor.
    pub(crate) fn session_identity(
        &self,
        base: &str,
        instructions: Option<&str>,
        items: &[Value],
        previous_response_id: Option<&str>,
    ) -> Result<String> {
        let Some(instructions) = instructions.filter(|text| !text.is_empty()) else {
            return Ok(base.to_owned());
        };
        // Checkpoints are authenticated and expanded after session selection.
        if items.iter().any(checkpoint::is_checkpoint_item) {
            return Ok(base.to_owned());
        }
        let persona = persona_fingerprint(instructions);
        // Both strings and arrays can carry just the new turn. Resolve the
        // owner before treating a missing array as an empty conversation.
        if let Some(previous) = previous_response_id
            && let Some(owner) = self.lock()?.response_owner(previous)?
        {
            if owner == base || owner == forked_session(base, &persona) {
                return Ok(owner);
            }
            // Let begin_chained_turn reject a foreign owner without changing
            // the persona anchor for this thread.
            return Ok(base.to_owned());
        }
        if items.is_empty() {
            return Ok(base.to_owned());
        }
        let (history_len, divergence, drops_summary) = self.history_shape(base, items)?;
        let mut anchors = self.lock_anchors()?;
        let continues = history_len > 0 && divergence == history_len;
        let replays = !continues && history_len > 0 && items.len() > history_len && !drops_summary;
        match anchors.entries.get(base).map(|(anchor, _)| anchor.as_str()) {
            None => {
                if history_len > 0 && !continues && !replays {
                    let forked = forked_session(base, &persona);
                    tracing::info!(
                        session = %session_display_name(base),
                        forked = %session_display_name(&forked),
                        "archived session belongs to another persona"
                    );
                    return Ok(forked);
                }
                Self::remember_anchor(&mut anchors, base, persona);
                Ok(base.to_owned())
            }
            Some(anchor) if anchor == persona => {
                Self::touch_anchor(&mut anchors, base);
                Ok(base.to_owned())
            }
            Some(_) => {
                if continues || replays {
                    Self::remember_anchor(&mut anchors, base, persona);
                    return Ok(base.to_owned());
                }
                let forked = forked_session(base, &persona);
                tracing::info!(
                    session = %session_display_name(base),
                    forked = %session_display_name(&forked),
                    "auxiliary persona forked off the session"
                );
                Ok(forked)
            }
        }
    }

    fn touch_anchor(anchors: &mut AnchorTable, base: &str) {
        anchors.next_seq = anchors.next_seq.wrapping_add(1);
        let seq = anchors.next_seq;
        if let Some((_, last_used)) = anchors.entries.get_mut(base) {
            *last_used = seq;
        }
    }

    /// Records a persona anchor, evicting the least-recently-used one at the cap.
    fn remember_anchor(anchors: &mut AnchorTable, base: &str, persona: String) {
        anchors.next_seq = anchors.next_seq.wrapping_add(1);
        let seq = anchors.next_seq;
        if anchors.entries.len() >= MAX_SESSION_ANCHORS
            && !anchors.entries.contains_key(base)
            && let Some(evicted) = anchors
                .entries
                .iter()
                .min_by_key(|(_, (_, last_used))| *last_used)
                .map(|(key, _)| key.clone())
        {
            anchors.entries.remove(&evicted);
        }
        anchors.entries.insert(base.to_owned(), (persona, seq));
    }

    /// Longest common prefix between the archived history and the incoming
    /// items, the archived length, and whether divergence discards a summary.
    fn history_shape(&self, key: &str, items: &[Value]) -> Result<(usize, usize, bool)> {
        let store = self.lock()?;
        let (history_len, divergence) = store.history_prefix(key, items, fingerprint, 0)?;
        let drops_summary = history_len > 0 && store.has_block_at_or_after(key, divergence)?;
        Ok((history_len, divergence, drops_summary))
    }

    fn lock_anchors(&self) -> Result<std::sync::MutexGuard<'_, AnchorTable>> {
        self.anchors
            .lock()
            .map_err(|_| anyhow!("context anchor lock is poisoned"))
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Store>> {
        self.store
            .lock()
            .map_err(|_| anyhow!("context store lock is poisoned"))
    }

    pub fn begin_turn(
        &self,
        session: &str,
        items: &[Value],
        window_tokens: u64,
    ) -> Result<TurnView> {
        self.current_view(session, window_tokens, Some(Cow::Borrowed(items)))
    }

    /// Only full replays supply input. Internal rounds read committed segments.
    pub(crate) fn current_view(
        &self,
        session: &str,
        window_tokens: u64,
        incoming: Option<Cow<'_, [Value]>>,
    ) -> Result<TurnView> {
        let mut store = self.lock()?;
        let (session_row, fresh) = if let Some(items) = incoming {
            let (row, tokens) = store.sync_history(session, &items, fingerprint)?;
            // Only newly written originals are interchangeable with the input.
            // A matching fingerprint can still hide different ids or metadata.
            (row, tokens.map(|tokens| (items, tokens)))
        } else {
            (store.ensure_session(session)?, None)
        };
        let segments = store.segments(session, session_row.revision)?;
        let (rendered, written_tokens) = match fresh {
            Some((items, tokens))
                if segments.len() == items.len()
                    && segments
                        .iter()
                        .all(|segment| segment.kind == SegmentKind::Message) =>
            {
                (items.into_owned(), Some(tokens))
            }
            _ => (render_view(&store, session, &segments)?, None),
        };
        drop(store);
        let protection = compute_protection(&segments, &rendered, &self.settings);
        let estimated = written_tokens
            .unwrap_or_else(|| {
                rendered.iter().fold(0u64, |total, item| {
                    total.saturating_add(estimate_item_tokens(item))
                })
            })
            .saturating_add(estimate_text_tokens(GUIDANCE));
        Ok(TurnView {
            revision: session_row.revision,
            items: rendered,
            estimated_tokens: estimated,
            window_tokens,
            protection,
        })
    }

    pub(crate) fn history_anchor(&self, session: &str) -> Result<(usize, Option<String>)> {
        self.lock()?.history_anchor(session)
    }

    pub(crate) fn checkpoint_token(
        &self,
        session: &str,
        model: &str,
        secret: &str,
    ) -> Result<String> {
        let mut store = self.lock()?;
        let session_row = store.ensure_session(session)?;
        let (history_len, history_tip) = store.history_anchor(session)?;
        checkpoint::encode(
            model,
            session,
            session_row.revision,
            history_len,
            history_tip,
            secret,
        )
        .map_err(|error| anyhow!(error.to_string()))
    }

    /// Reconstruct only the effective view. Stable history references make
    /// retries comparable even after the bodies behind a summary have expired.
    pub(crate) fn begin_chained_turn(
        &self,
        session: &str,
        response_id: &str,
        incoming: Vec<Value>,
        window_tokens: u64,
        scope: super::client_tools::ChainScope,
    ) -> Result<TurnView> {
        let mut store = self.lock()?;
        let Some(owner) = store.response_owner(response_id)? else {
            require_client_history(&store, session, response_id, &incoming)?;
            scope.check()?;
            drop(store);
            return self.current_view(session, window_tokens, Some(Cow::Owned(incoming)));
        };
        if owner != session {
            bail!(
                "response id {response_id} belongs to context session {}",
                session_display_name(&owner)
            );
        }
        // Validate scope after the original ownership check but before sync_history
        // can append a rejected delta or alter the next response anchor.
        scope.check()?;
        if has_client_history(&incoming) {
            let (history_len, overlap) =
                store.history_prefix(session, &incoming, fingerprint, 0)?;
            if overlap > 0 && (overlap == history_len || overlap < incoming.len()) {
                drop(store);
                return self.current_view(session, window_tokens, Some(Cow::Owned(incoming)));
            }
        }
        let anchor = store.response_anchor(session, response_id)?;
        let Some((mut output, prefix_len, tip)) = anchor else {
            bail!("unknown response id {response_id}");
        };
        if output.iter().any(checkpoint::is_checkpoint_item) {
            // A compaction response carries a checkpoint instead of assistant
            // output. Replaying it as history would expose the opaque item, so
            // resume through the same checkpoint path a live connection uses.
            output.extend(incoming);
            drop(store);
            let secret = crate::config::ensure_compaction_secret()
                .map_err(|error| anyhow!(error.to_string()))?;
            return self.begin_checkpoint_turn(
                session,
                None,
                false,
                &output,
                &secret,
                window_tokens,
            );
        }
        let Some(prefix_len) = prefix_len else {
            // Legacy mappings have no position anchor. Preserve their old
            // behavior while their originals are still available.
            drop(store);
            // Expansion reads the anchor again under its own lock.
            drop(output);
            let expanded = self.expand_chained_input(session, response_id, &incoming)?;
            drop(incoming);
            return self.current_view(session, window_tokens, Some(Cow::Owned(expanded)));
        };
        // An exact replay can start with any role, for example an assistant
        // greeting. Match the archived input and this particular parent's
        // output without reading original bodies behind compressed blocks.
        if !output.is_empty()
            && let Some((prefix, rest)) = incoming.split_at_checked(prefix_len)
            && rest.len() >= output.len()
            && common_prefix_length(&output, rest)? == output.len()
            && store.history_prefix(session, prefix, fingerprint, 0)?.1 == prefix_len
        {
            drop(store);
            return self.current_view(session, window_tokens, Some(Cow::Owned(incoming)));
        }
        output.extend(incoming);
        store.sync_history_from(session, &output, fingerprint, prefix_len, tip.as_deref())?;
        drop(store);
        drop(output);
        self.current_view(session, window_tokens, None)
    }

    pub(crate) fn begin_checkpoint_turn(
        &self,
        session: &str,
        parent_session: Option<&str>,
        allow_desktop_fork: bool,
        items: &[Value],
        secret: &str,
        window_tokens: u64,
    ) -> Result<TurnView> {
        let index = items
            .iter()
            .rposition(checkpoint::is_checkpoint_item)
            .context("context input has no checkpoint")?;
        let token = items[index]
            .get("encrypted_content")
            .and_then(Value::as_str)
            .context("context checkpoint item has no token")?;
        let decoded =
            checkpoint::decode(token, secret).map_err(|error| anyhow!(error.to_string()))?;
        let inherited = decoded.session != session;
        let named_parent = parent_session == Some(decoded.session.as_str());
        if inherited {
            let client = session
                .split_once(SESSION_SEPARATOR)
                .map(|(client, _)| client);
            let source_client = decoded
                .session
                .split_once(SESSION_SEPARATOR)
                .map(|(client, _)| client);
            if client.is_none() || client != source_client {
                bail!("compaction checkpoint belongs to another context client");
            }
        }
        if inherited && !named_parent && (parent_session.is_some() || !allow_desktop_fork) {
            bail!(
                "compaction checkpoint belongs to context session {}",
                session_display_name(&decoded.session)
            );
        }
        let Some(prefix_len) = decoded.history_len else {
            if inherited && !named_parent {
                bail!("inherited compaction checkpoint has no history anchor");
            }
            let expanded = self
                .expand_checkpoint(&decoded.session, items, secret)?
                .context("context checkpoint could not be expanded")?;
            return self.current_view(session, window_tokens, Some(Cow::Owned(expanded)));
        };
        let mut store = self.lock()?;
        let mut stored = store.ensure_session(session)?;
        if inherited {
            let digest = ring::digest::digest(&ring::digest::SHA256, token.as_bytes());
            match store.inherited_checkpoint(session)? {
                Some(expected) if expected == digest.as_ref() => {}
                None if stored.next_ref == 1 => {
                    stored =
                        store.inherit_checkpoint(session, &decoded, prefix_len, digest.as_ref())?;
                }
                // Earlier releases supported explicit parent affinity without
                // recording the inherited token. Preserve those continuations.
                None if named_parent => {}
                _ => bail!(
                    "compaction checkpoint does not match this session's inherited checkpoint"
                ),
            }
        }
        if decoded.revision > stored.revision {
            bail!(
                "compaction checkpoint revision {} is newer than the archived session revision {}",
                decoded.revision,
                stored.revision
            );
        }
        store.sync_history_from(
            session,
            &items[index + 1..],
            fingerprint,
            prefix_len,
            decoded.history_tip.as_deref(),
        )?;
        drop(store);
        self.current_view(session, window_tokens, None)
    }

    /// Cleanup shares the turn's OS lock, so an active or cancelling request
    /// keeps all content until its last database operation has finished.
    pub(crate) fn maintain_archive(self: &std::sync::Arc<Self>, size_only: bool) -> Result<bool> {
        // Avoid scanning the entire body archive for migration on each eviction batch.
        let pending = self.lock()?.reclaim_archive(self, size_only)?;
        if pending || size_only {
            return Ok(pending);
        }
        let sessions = self
            .lock()?
            .maintenance_candidates(super::store::MAINTENANCE_BATCH_SIZE)?;
        let more_sessions = !sessions.is_empty();
        for session in sessions {
            let Some(_lease) = self.try_acquire_lease(&session)? else {
                continue;
            };
            self.lock()?.maintain_session(&session)?;
        }
        Ok(more_sessions)
    }

    /// CLI maintenance uses the same leased, bounded migration as the worker.
    pub fn maintain(self: &std::sync::Arc<Self>, batches: usize, compact: bool) -> Result<Value> {
        anyhow::ensure!(
            (1..=1000).contains(&batches),
            "maintenance batches must be between 1 and 1000"
        );
        let mut pending = false;
        for _ in 0..batches {
            pending = self.maintain_archive(false)?;
            if !pending {
                break;
            }
        }
        if compact {
            self.lock()?.compact()?;
        }
        let mut report = self.lock()?.storage_stats()?;
        report["pending"] = json!(pending);
        Ok(report)
    }

    /// Replaces a local compaction checkpoint with the archived history plus
    /// whatever the client sent after it. Returns None when the input carries
    /// no checkpoint, so callers keep the existing flow.
    pub fn expand_checkpoint(
        &self,
        session: &str,
        items: &[Value],
        secret: &str,
    ) -> Result<Option<Vec<Value>>> {
        let Some(index) = items.iter().rposition(checkpoint::is_checkpoint_item) else {
            return Ok(None);
        };
        let token = items[index]
            .get("encrypted_content")
            .and_then(Value::as_str)
            .context("context checkpoint item has no token")?;
        let decoded =
            checkpoint::decode(token, secret).map_err(|error| anyhow!(error.to_string()))?;
        if decoded.session != session {
            bail!(
                "compaction checkpoint belongs to context session {}",
                crate::context::types::session_display_name(&decoded.session)
            );
        }
        let mut store = self.lock()?;
        let stored = store.ensure_session(session)?;
        if decoded.revision > stored.revision {
            bail!(
                "compaction checkpoint revision {} is newer than the archived session revision {}",
                decoded.revision,
                stored.revision
            );
        }
        let mut expanded = store.history_items(session)?;
        drop(store);
        if expanded.is_empty() {
            bail!(
                "context session {} has no archived history",
                crate::context::types::session_display_name(session)
            );
        }
        expanded.extend(items[index + 1..].iter().cloned());
        Ok(Some(expanded))
    }

    /// Rebuilds the full input for a chained request that carries only a delta.
    ///
    /// The archived originals plus the recorded output of the previous
    /// response are the client-visible conversation, so an upstream call
    /// always restarts from the full view instead of a stale response id. A
    /// client that resends its own history is left untouched.
    pub fn expand_chained_input(
        &self,
        session: &str,
        response_id: &str,
        incoming: &[Value],
    ) -> Result<Vec<Value>> {
        let store = self.lock()?;
        let owner = store.response_owner(response_id)?;
        let Some(recorded) = store.response_output(session, response_id)? else {
            if let Some(owner) = owner {
                bail!(
                    "response id {response_id} belongs to context session {}",
                    crate::context::types::session_display_name(&owner)
                );
            }
            require_client_history(&store, session, response_id, incoming)?;
            return Ok(incoming.to_vec());
        };
        let mut full = store.history_items(session)?;
        full.extend(recorded);
        let overlap = common_prefix_length(&full, incoming)?;
        if overlap == full.len() && incoming.len() >= full.len() {
            return Ok(incoming.to_vec());
        }
        if overlap == 0 || overlap == incoming.len() || !has_client_history(incoming) {
            full.extend_from_slice(incoming);
            return Ok(full);
        }
        tracing::warn!(
            response_id,
            overlap,
            "context engine trusts a divergent client history"
        );
        Ok(incoming.to_vec())
    }

    /// Commits the response mapping a later chained request relies on.
    pub fn record_response(
        &self,
        session: &str,
        response_id: &str,
        revision: Option<i64>,
        output: &[Value],
    ) -> Result<()> {
        let mut store = self.lock()?;
        let revision = match revision {
            Some(revision) => revision,
            None => store.ensure_session(session)?.revision,
        };
        store.record_response(session, response_id, revision, output)
    }

    pub fn execute_tool(
        &self,
        session: &str,
        revision: i64,
        name: &str,
        arguments: &Value,
        window_tokens: u64,
    ) -> Result<ToolExecution> {
        if !is_context_tool(name) {
            bail!("unknown context tool {name}");
        }
        let mut store = self.lock()?;
        let session_row = store.ensure_session(session)?;
        if session_row.revision != revision {
            bail!(
                "context revision changed from {revision} to {}",
                session_row.revision
            );
        }
        let segments = store.segments(session, revision)?;
        match name {
            super::types::TOOL_COMPRESS => {
                let (block_id, new_revision) = compress(
                    &mut store,
                    session,
                    revision,
                    &segments,
                    &self.settings,
                    arguments,
                )?;
                Ok(ToolExecution {
                    content: json!({"ok": true, "block_id": block_id, "revision": new_revision})
                        .to_string(),
                    revision: new_revision,
                })
            }
            super::types::TOOL_DECOMPRESS => {
                let block_id = arguments
                    .get("block_id")
                    .and_then(Value::as_str)
                    .context("decompress requires block_id")?;
                let apply = arguments
                    .get("apply")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let block = store
                    .block(session, block_id)?
                    .with_context(|| format!("block {block_id} does not exist"))?;
                if !apply {
                    let expired_refs = store.expired_direct_refs(
                        session,
                        block
                            .direct_refs
                            .iter()
                            .map(|r| (r.kind, r.reference.as_str())),
                    )?;
                    return Ok(ToolExecution {
                        content: json!({
                            "ok": true,
                            "block_id": block.id,
                            "tier": block.tier.as_u8(),
                            "topic": block.topic,
                            "direct_refs": block.direct_refs.iter().map(|entry| &entry.reference).collect::<Vec<_>>(),
                            "full_refs": block.full_refs,
                            "can_decompress": expired_refs.is_empty(),
                            "expired_refs": expired_refs,
                        })
                        .to_string(),
                        revision,
                    });
                }
                let new_revision = store.restore_block(session, revision, block_id)?;
                Ok(ToolExecution {
                    content: json!({"ok": true, "block_id": block_id, "revision": new_revision})
                        .to_string(),
                    revision: new_revision,
                })
            }
            super::types::TOOL_SEARCH => {
                let query = arguments
                    .get("query")
                    .and_then(Value::as_str)
                    .context("search requires query")?;
                let limit = arguments
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(5)
                    .clamp(1, 20) as usize;
                let hits = store.search(session, query, limit)?;
                let expired_count = store.expired_message_count(session)?;
                Ok(ToolExecution {
                    content: json!({
                        "ok": true,
                        "expired_message_count": expired_count,
                        "complete": expired_count == 0,
                        "hits": hits.iter().map(|hit| json!({
                            "kind": hit.kind,
                            "reference": hit.reference,
                            "title": hit.title,
                            "snippet": hit.snippet,
                        })).collect::<Vec<_>>(),
                    })
                    .to_string(),
                    revision,
                })
            }
            super::types::TOOL_STATUS => {
                let status = status(&store, session, revision, window_tokens, &self.settings)?;
                Ok(ToolExecution {
                    content: serde_json::to_string(&status).context("encode context status")?,
                    revision,
                })
            }
            other => bail!("unknown context tool {other}"),
        }
    }

    pub fn status(
        &self,
        session: &str,
        window_tokens: u64,
        enabled: bool,
    ) -> Result<ContextStatus> {
        let mut store = self.lock()?;
        let session_row = store.ensure_session(session)?;
        let mut status = status(
            &store,
            session,
            session_row.revision,
            window_tokens,
            &self.settings,
        )?;
        status.enabled = enabled;
        Ok(status)
    }

    /// Builds and stamps the upstream-compatible nudge under the session lease.
    pub(crate) fn pressure_note(
        &self,
        session: &str,
        view: &TurnView,
        advise: bool,
    ) -> Result<String> {
        let store = self.lock()?;
        let segments = store.segments(session, view.revision)?;
        let ranges = if segments.len() == view.items.len() {
            compressible_ranges(
                &store,
                session,
                &segments,
                Some(&view.items),
                &view.protection,
                self.settings.max_tier,
            )?
        } else {
            // A stale view cannot safely map segment positions to messages.
            // Skip suggestions, not the request; writes still check revision.
            tracing::warn!(
                revision = view.revision,
                "context view changed before nudge"
            );
            Vec::new()
        };
        let mut tiers: [PendingTier; 3] = std::array::from_fn(|_| PendingTier::default());
        let positions: HashMap<&str, usize> = segments
            .iter()
            .enumerate()
            .map(|(index, segment)| (segment.reference.as_str(), index))
            .collect();
        for range in ranges {
            let tier = match range.tier.as_str() {
                "t1" => 0,
                "t2" => 1,
                "t3" => 2,
                _ => bail!("invalid compression candidate tier {}", range.tier),
            };
            // Match the kernel minCompressRange gate on actual message text,
            // not JSON framing or rounded-up token estimates.
            if tier == 0 {
                let mut chars = 0;
                let start = positions
                    .get(range.start.as_str())
                    .context("candidate start is missing")?;
                let end = positions
                    .get(range.end.as_str())
                    .context("candidate end is missing")?;
                for item in &view.items[*start..=*end] {
                    chars += message_chars(item);
                    if chars >= MIN_RANGE_CHARS {
                        break;
                    }
                }
                if chars < MIN_RANGE_CHARS {
                    continue;
                }
                tiers[tier].tokens = tiers[tier].tokens.saturating_add(range.estimated_tokens);
            }
            if tiers[tier].oldest.is_none() {
                tiers[tier].oldest = Some((range.start, range.end));
            }
        }
        // Distillation mass counts active summaries, without topic/framing
        // overhead, as pendingByTier does in the upstream kernel.
        for segment in segments
            .iter()
            .filter(|segment| segment.kind == SegmentKind::Block)
        {
            let block = store
                .block(session, &segment.reference)?
                .with_context(|| format!("context block {} is missing", segment.reference))?;
            let tier = usize::from(block.tier.as_u8());
            if tier < 3 {
                tiers[tier].tokens = tiers[tier]
                    .tokens
                    .saturating_add(estimate_text_tokens(&block.summary));
                tiers[tier].blocks += 1;
            }
        }
        // Host ranges must be executable: a protected or isolated block is
        // not an actionable distillation target in this contiguous adapter.
        for tier in &mut tiers {
            if tier.oldest.is_none() {
                tier.tokens = 0;
                tier.blocks = 0;
            }
        }
        let mut state = store.nudge_state(session)?;
        let note = state.note(
            view.estimated_tokens,
            view.window_tokens,
            &self.settings,
            &tiers,
            advise,
        );
        if advise {
            store.save_nudge_state(session, &state)?;
        }
        Ok(note)
    }

    pub fn sessions(&self) -> Result<Vec<SessionSummary>> {
        let store = self.lock()?;
        store.session_summaries()
    }

    /// Records the billed usage of one upstream round so the console can show
    /// the cache hit rate of a context session.
    pub(crate) fn record_turn(&self, session: &str, sample: TurnSample) -> Result<()> {
        self.lock()?
            .record_turn(session, sample)
            .with_context(|| format!("record turn usage for {}", session_display_name(session)))
    }

    /// Compression and cache totals per session for the console page.
    pub fn stats(&self, _window_tokens: u64, enabled: bool) -> Result<ContextStats> {
        let usage = self.lock()?.session_usage(-1, None)?;
        let mut totals = Self::usage_totals(&usage);
        let sessions = self.describe_sessions(usage)?;
        for session in &sessions {
            totals.view_tokens = totals.view_tokens.saturating_add(session.view_tokens);
            totals.expired_messages = totals
                .expired_messages
                .saturating_add(session.expired_messages);
        }
        Ok(ContextStats {
            enabled,
            sessions,
            totals,
        })
    }

    // First-party CLI projections. Summary reads aggregates only. The page
    // resolves titles and decodes view items for the selected sessions.
    #[doc(hidden)]
    pub fn stats_summary(&self) -> Result<StatsTotals> {
        let usage = self.lock()?.session_usage(-1, None)?;
        Ok(Self::usage_totals(&usage))
    }

    #[doc(hidden)]
    pub fn stats_page(
        &self,
        limit: u32,
        before: Option<&(i64, String)>,
    ) -> Result<(Vec<SessionStats>, bool)> {
        let mut usage = self.lock()?.session_usage(i64::from(limit) + 1, before)?;
        let has_more = usage.len() > limit as usize;
        usage.truncate(limit as usize);
        Ok((self.describe_sessions(usage)?, has_more))
    }

    fn usage_totals(usage: &[SessionUsage]) -> StatsTotals {
        let mut totals = StatsTotals {
            sessions: usage.len() as u64,
            ..StatsTotals::default()
        };
        for row in usage {
            totals.messages = totals.messages.saturating_add(row.messages);
            totals.compressions = totals.compressions.saturating_add(row.compressions);
            totals.saved_tokens = totals.saved_tokens.saturating_add(row.saved_tokens);
            totals.cache.merge(&row.cache);
        }
        totals
    }

    fn describe_sessions(&self, usage: Vec<SessionUsage>) -> Result<Vec<SessionStats>> {
        let mut displays = HashMap::new();
        for client in crate::clients::session_titles::TITLE_CLIENTS {
            let rows: Vec<_> = usage
                .iter()
                .filter(|row| {
                    row.session
                        .split(SESSION_SEPARATOR)
                        .next()
                        .is_some_and(|label| {
                            label.eq_ignore_ascii_case(client.display_name())
                                // Generic routing keeps the archive identity, but may
                                // still resolve a native client's exact title/alias.
                                || (label == "gateway"
                                    && (row.codex_thread_id.is_none()
                                        || client == crate::gateway_access::GatewayClient::Codex))
                        })
                })
                .collect();
            let wanted: HashSet<&str> = rows
                .iter()
                .filter_map(|row| {
                    row.codex_thread_id
                        .as_deref()
                        .or_else(|| row.session.split(SESSION_SEPARATOR).nth(1))
                })
                .collect();
            if wanted.is_empty() {
                continue;
            }
            let mut titles = HashMap::new();
            crate::clients::session_titles::visit_titles(
                client,
                |id| {
                    session_aliases(id)
                        .iter()
                        .any(|alias| wanted.contains(alias.as_str()))
                },
                |id, title| {
                    for alias in session_aliases(&id) {
                        if wanted.contains(alias.as_str()) {
                            titles.insert(alias, title.clone());
                        }
                    }
                },
            );
            for row in rows {
                let id = row
                    .codex_thread_id
                    .as_deref()
                    .or_else(|| row.session.split(SESSION_SEPARATOR).nth(1));
                if let Some(title) = id.and_then(|id| titles.get(id)) {
                    displays.insert(row.session.clone(), title.clone());
                }
            }
        }
        let session_revs: Vec<(&str, i64)> = usage
            .iter()
            .map(|row| (row.session.as_str(), row.revision))
            .collect();
        let preview_keys: Vec<&str> = usage
            .iter()
            .filter(|row| !displays.contains_key(&row.session))
            .map(|row| row.session.as_str())
            .collect();
        let (mut view_stats, mut previews) = {
            let store = self.lock()?;
            let view_stats =
                store.session_view_stats(&session_revs, estimate_text_tokens(GUIDANCE))?;
            let previews = store.session_previews_batch(&preview_keys)?;
            (view_stats, previews)
        };
        let mut sessions = Vec::with_capacity(usage.len());
        for row in usage {
            let stats = view_stats
                .remove(&row.session)
                .unwrap_or(super::store::SessionViewStats {
                    view_tokens: estimate_text_tokens(GUIDANCE),
                    tiers: super::types::TierCounts::default(),
                    expired_messages: 0,
                });
            let title = match displays.remove(&row.session) {
                Some(title) => Some(title),
                None => previews.remove(&row.session).flatten().map(|preview| {
                    let client = row
                        .session
                        .split(SESSION_SEPARATOR)
                        .next()
                        .unwrap_or("gateway");
                    format!("{client} / {preview}")
                }),
            };
            let display = title
                .map(
                    |title| match row.session.splitn(3, SESSION_SEPARATOR).nth(2) {
                        Some(persona) => format!("{title} / {persona}"),
                        None => title,
                    },
                )
                .unwrap_or_else(|| session_display_name(&row.session));
            sessions.push(SessionStats {
                display,
                session: row.session,
                revision: row.revision,
                updated_at: row.updated_at,
                messages: row.messages,
                compressions: row.compressions,
                saved_tokens: row.saved_tokens,
                view_tokens: stats.view_tokens,
                expired_messages: stats.expired_messages,
                tiers: stats.tiers,
                cache: row.cache,
            });
        }
        Ok(sessions)
    }

    pub fn export(&self, session: &str) -> Result<Value> {
        let store = self.lock()?;
        store.export(session, false)
    }

    /// Export visualization metadata without transferring archived message bodies.
    pub fn export_compact(&self, session: &str) -> Result<Value> {
        let store = self.lock()?;
        store.export(session, true)
    }
}

// Resolve historical routing namespaces without changing stored session keys.
fn session_aliases(id: &str) -> [String; 4] {
    [
        id.to_owned(),
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, id.as_bytes()).to_string(),
        uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_URL,
            format!("thread-id\0{id}").as_bytes(),
        )
        .to_string(),
        uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_URL,
            format!("thread-id\0{id}\0prompt-cache-key\0{id}").as_bytes(),
        )
        .to_string(),
    ]
}

/// A suffix can contain a complete exchange of its own. Require the opening
/// through the first user request before replacing an existing archive.
fn require_client_history(
    store: &Store,
    session: &str,
    response_id: &str,
    incoming: &[Value],
) -> Result<()> {
    if !replays_opening(store, session, incoming)? {
        bail!(
            "unknown response id {response_id}. Resend the full conversation history from the original request"
        );
    }
    tracing::warn!("context engine rebuilds an unknown response id from the client history");
    Ok(())
}

fn replays_opening(store: &Store, session: &str, items: &[Value]) -> Result<bool> {
    let Some(first) = items.iter().position(|item| item["role"] == "user") else {
        return Ok(false);
    };
    // A greeting is part of the opening to verify. Only a reply *after*
    // the first user request counts as evidence of an earlier exchange.
    if !has_client_history(&items[first..]) {
        return Ok(false);
    }
    let (length, shared) = store.history_prefix(session, &items[..=first], fingerprint, 0)?;
    if length == 0 {
        // Without a local opening we cannot authenticate a leading reply.
        return Ok(first == 0 || has_client_history(items));
    }
    if shared > first {
        return Ok(true);
    }
    if shared < first {
        return Ok(false);
    }
    // Responses clients also send a single text prompt in shorthand. Compare
    // the other representation without rewriting the client's actual items.
    let alternate = match &items[first]["content"] {
        Value::String(text) => json!({
            "type":"message", "role":"user", "content":[{"type":"input_text","text":text}]
        }),
        Value::Array(parts)
            if parts.len() == 1
                && parts[0]["type"] == "input_text"
                && parts[0]["text"].is_string() =>
        {
            json!({"role":"user", "content":parts[0]["text"]})
        }
        _ => return Ok(false),
    };
    let (_, shared) = store.history_prefix(session, &[alternate], fingerprint, first)?;
    Ok(shared == 1)
}

fn common_prefix_length(left: &[Value], right: &[Value]) -> Result<usize> {
    let mut length = 0;
    for (left, right) in left.iter().zip(right) {
        if fingerprint(left)? != fingerprint(right)? {
            break;
        }
        length += 1;
    }
    Ok(length)
}

/// A repeated opening and further user messages can all be one new delta.
/// A replay also carries a response following the initial request.
fn has_client_history(items: &[Value]) -> bool {
    let mut conversation = items.iter().skip_while(|item| {
        matches!(item["role"].as_str(), Some("developer" | "system"))
            || item["type"] == "configuration_update"
    });
    if conversation
        .next()
        .is_none_or(|item| item["role"] != "user")
    {
        return false;
    }
    conversation.any(|item| {
        item["role"] == "assistant"
            || matches!(
                item["type"].as_str(),
                Some(
                    "function_call"
                        | "custom_tool_call"
                        | "tool_search_call"
                        | "local_shell_call"
                        | "computer_call"
                        | "code_interpreter_call"
                        | "image_generation_call"
                        | "mcp_approval_request"
                )
            )
    })
}

/// Stable short fingerprint of a persona's instructions text.
fn persona_fingerprint(instructions: &str) -> String {
    let digest = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, instructions.as_bytes());
    digest.simple().to_string()[..16].to_owned()
}

fn forked_session(base: &str, persona: &str) -> String {
    format!("{base}{SESSION_SEPARATOR}sub:{persona}")
}

fn render_view(store: &Store, session: &str, segments: &[SegmentRow]) -> Result<Vec<Value>> {
    let mut items = Vec::with_capacity(segments.len());
    for segment in segments {
        match segment.kind {
            SegmentKind::Message => {
                let raw = store
                    .message_json(session, &segment.reference)?
                    .with_context(|| {
                        format!("archived message {} is missing", segment.reference)
                    })?;
                let item: Value = serde_json::from_str(&raw).context("decode archived message")?;
                items.push(item);
            }
            SegmentKind::Block => {
                let block = store
                    .block(session, &segment.reference)?
                    .with_context(|| format!("context block {} is missing", segment.reference))?;
                items.push(super::store::render_block_item(
                    &block.id,
                    block.tier,
                    &block.topic,
                    &block.summary,
                    &block.direct_refs,
                ));
            }
        }
    }
    Ok(items)
}

/// `rendered` is the output of `render_view` for the same segments: one item
/// per segment, so archived messages are borrowed instead of decoded again.
fn compute_protection(
    segments: &[SegmentRow],
    rendered: &[Value],
    settings: &crate::config::ContextSettings,
) -> Protection {
    let items: Vec<Option<&Value>> = segments
        .iter()
        .zip(rendered)
        .map(|(segment, item)| match segment.kind {
            SegmentKind::Message => Some(item),
            SegmentKind::Block => None,
        })
        .collect();
    let mut protected: HashMap<usize, String> = HashMap::new();
    let mut first_user = None;
    let mut last_user = None;
    for (index, item) in items.iter().enumerate() {
        let Some(item) = item else { continue };
        if item.get("type").and_then(Value::as_str) == Some("configuration_update") {
            protected.insert(index, "active configuration".to_owned());
        }
        match item.get("role").and_then(Value::as_str) {
            Some("system" | "developer") => {
                protected
                    .entry(index)
                    .or_insert_with(|| "system instructions".to_owned());
            }
            Some("user") => {
                first_user.get_or_insert(index);
                last_user = Some(index);
            }
            _ => {}
        }
    }
    if let Some(first) = first_user {
        protected
            .entry(first)
            .or_insert_with(|| "first user message".to_owned());
    }
    if let Some(last) = last_user {
        protected
            .entry(last)
            .or_insert_with(|| "latest user message".to_owned());
    }
    let message_indices = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.is_some())
        .map(|(index, _)| index)
        .rev();
    for index in message_indices.clone().take(settings.protected_messages) {
        protected
            .entry(index)
            .or_insert_with(|| "recent message".to_owned());
    }
    let mut accumulated = 0u64;
    for index in message_indices {
        if accumulated >= settings.protected_tokens {
            break;
        }
        protected
            .entry(index)
            .or_insert_with(|| "recent token window".to_owned());
        if let Some(item) = &items[index] {
            accumulated = accumulated.saturating_add(estimate_item_tokens(item));
        }
    }
    protect_tool_units(&items, &mut protected);
    let mut protection = Protection::default();
    for (index, segment) in segments.iter().enumerate() {
        if let Some(reason) = protected.get(&index) {
            protection.protected.push(segment.reference.clone());
            protection.reasons.push(reason.clone());
        }
    }
    protection
}

fn protect_tool_units(items: &[Option<&Value>], protected: &mut HashMap<usize, String>) {
    let mut calls = Vec::new();
    let mut outputs = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        let Some(item) = item else { continue };
        let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let call_id = item.get("call_id").and_then(Value::as_str);
        match (kind, call_id) {
            ("function_call" | "custom_tool_call", Some(call_id)) => calls.push((index, call_id)),
            ("function_call_output" | "custom_tool_call_output", Some(call_id)) => {
                outputs.insert(call_id, index);
            }
            _ => {}
        }
    }
    for (index, call_id) in &calls {
        if !outputs.contains_key(call_id) {
            for later in *index..items.len() {
                protected
                    .entry(later)
                    .or_insert_with(|| "incomplete tool call".to_owned());
            }
            break;
        }
    }
    for (index, call_id) in &calls {
        if let Some(output_index) = outputs.get(call_id) {
            if protected.contains_key(index) {
                protected
                    .entry(*output_index)
                    .or_insert_with(|| "tool call unit".to_owned());
            }
            if protected.contains_key(output_index) {
                protected
                    .entry(*index)
                    .or_insert_with(|| "tool call unit".to_owned());
            }
        }
    }
}

fn compress(
    store: &mut Store,
    session: &str,
    revision: i64,
    segments: &[SegmentRow],
    settings: &crate::config::ContextSettings,
    arguments: &Value,
) -> Result<(String, i64)> {
    let summary = arguments
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|summary| !summary.is_empty())
        .context("compress requires a non-empty summary")?;
    let topic = arguments
        .get("topic")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
        .unwrap_or("context");
    let range = covered_segments(segments, arguments)?;
    let covered = &segments[range.clone()];
    let rendered = render_view(store, session, segments)?;
    // Both protection and tool-pair validation zip these slices by position.
    if segments.len() != rendered.len() {
        bail!("compression view does not match the archived segments");
    }
    let protection = compute_protection(segments, &rendered, settings);
    for segment in covered {
        if protection.protected.contains(&segment.reference) {
            bail!("cannot compress protected segment {}", segment.reference);
        }
    }
    // render_view returns exactly one item per segment from this revision.
    // Borrow the same snapshot for both validation and the shrink check.
    validate_tool_selection(segments, &rendered, &range)?;
    let tier = compression_tier(store, session, covered)?;
    if tier.as_u8() > settings.max_tier {
        bail!(
            "compression tier {} exceeds the configured max_tier {}",
            tier.as_u8(),
            settings.max_tier
        );
    }
    let mut direct_refs = Vec::with_capacity(covered.len());
    let mut full_refs = Vec::with_capacity(covered.len());
    let mut covered_tokens = 0u64;
    for (segment, item) in covered.iter().zip(&rendered[range]) {
        direct_refs.push(DirectRef {
            kind: segment.kind,
            reference: segment.reference.clone(),
            position: segment.position,
            end_position: segment.end_position,
        });
        match segment.kind {
            SegmentKind::Message => {
                covered_tokens = covered_tokens.saturating_add(estimate_item_tokens(item));
                full_refs.push(segment.reference.clone());
            }
            SegmentKind::Block => {
                let block = store
                    .block(session, &segment.reference)?
                    .with_context(|| format!("context block {} is missing", segment.reference))?;
                let rendered = format!("{} {}", block.topic, block.summary);
                covered_tokens = covered_tokens
                    .saturating_add(estimate_text_tokens(&rendered))
                    .saturating_add(8);
                for reference in block.full_refs {
                    if !full_refs.contains(&reference) {
                        full_refs.push(reference);
                    }
                }
            }
        }
    }
    drop(rendered);
    let replacement_tokens = estimate_text_tokens(topic)
        .saturating_add(estimate_text_tokens(summary))
        .saturating_add(16);
    if replacement_tokens >= covered_tokens {
        bail!(
            "summary does not shrink the context: {} tokens replaced by {}",
            covered_tokens,
            replacement_tokens
        );
    }
    store.apply_compression(
        session,
        revision,
        covered,
        tier,
        topic,
        summary,
        &direct_refs,
        &full_refs,
        covered_tokens,
        replacement_tokens,
    )
}

fn validate_tool_selection(
    segments: &[SegmentRow],
    rendered: &[Value],
    covered: &Range<usize>,
) -> Result<()> {
    let mut units: HashMap<&str, (bool, bool)> = HashMap::new();
    for (index, (segment, item)) in segments.iter().zip(rendered).enumerate() {
        if segment.kind != SegmentKind::Message {
            continue;
        }
        if !matches!(
            item.get("type").and_then(Value::as_str),
            Some(
                "function_call"
                    | "function_call_output"
                    | "custom_tool_call"
                    | "custom_tool_call_output"
            )
        ) {
            continue;
        }
        // Host observations can use a tool-output shape without representing
        // an actual call. As in protect_tool_units, only identified calls
        // form protocol units; an unrelated observation cannot block a range.
        let Some(call_id) = item
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        else {
            continue;
        };
        let (inside, outside) = units.entry(call_id).or_default();
        if covered.contains(&index) {
            *inside = true;
        } else {
            *outside = true;
        }
    }
    for (call_id, (inside, outside)) in units {
        // Even old, unprotected tool pairs are one indivisible protocol unit.
        if inside && outside {
            bail!("compression would split tool call {call_id} from its output");
        }
    }
    Ok(())
}

fn covered_segments(segments: &[SegmentRow], arguments: &Value) -> Result<Range<usize>> {
    // Merge half-open intervals without expanding overlapping ranges into
    // one entry per segment or cloning the selected rows.
    let mut intervals = Vec::new();
    if let Some(ids) = arguments.get("block_ids").and_then(Value::as_array) {
        for id in ids {
            let id = id.as_str().context("block_ids entries must be strings")?;
            let index = segments
                .iter()
                .position(|segment| segment.reference == id)
                .with_context(|| format!("block {id} is not in the current view"))?;
            intervals.push((index, index + 1));
        }
    }
    if let Some(ranges) = arguments.get("ranges").and_then(Value::as_array) {
        for range in ranges {
            let start = range
                .get("start")
                .and_then(Value::as_str)
                .context("range start must be a string")?;
            let end = range
                .get("end")
                .and_then(Value::as_str)
                .context("range end must be a string")?;
            let start_index = segments
                .iter()
                .position(|segment| segment.reference == start)
                .with_context(|| format!("segment {start} is not in the current view"))?;
            let end_index = segments
                .iter()
                .position(|segment| segment.reference == end)
                .with_context(|| format!("segment {end} is not in the current view"))?;
            if start_index > end_index {
                bail!("range {start}..{end} is reversed");
            }
            intervals.push((start_index, end_index + 1));
        }
    }
    intervals.sort_unstable();
    let mut intervals = intervals.into_iter();
    let (start, mut end) = intervals
        .next()
        .context("compress requires ranges or block_ids")?;
    for (next_start, next_end) in intervals {
        if next_start > end {
            bail!("compression range is not contiguous");
        }
        end = end.max(next_end);
    }
    if end - start < 2 {
        bail!("compression needs at least two segments");
    }
    Ok(start..end)
}

fn compression_tier(store: &Store, session: &str, covered: &[SegmentRow]) -> Result<Tier> {
    if covered
        .iter()
        .all(|segment| segment.kind == SegmentKind::Message)
    {
        return Ok(Tier::One);
    }
    if covered
        .iter()
        .any(|segment| segment.kind == SegmentKind::Message)
    {
        bail!("cannot mix messages and summaries in one compression");
    }
    let mut tiers = HashSet::new();
    for segment in covered {
        let block = store
            .block(session, &segment.reference)?
            .with_context(|| format!("context block {} is missing", segment.reference))?;
        tiers.insert(block.tier.as_u8());
    }
    if tiers == HashSet::from([1]) {
        return Ok(Tier::Two);
    }
    if tiers.iter().any(|tier| *tier == 1) {
        bail!("cannot mix tier 1 summaries with tier 2 or tier 3 summaries");
    }
    Ok(Tier::Three)
}

fn status(
    store: &Store,
    session: &str,
    revision: i64,
    window_tokens: u64,
    settings: &crate::config::ContextSettings,
) -> Result<ContextStatus> {
    let segments = store.segments(session, revision)?;
    let expired = store.expired_direct_refs(
        session,
        segments.iter().map(|s| (s.kind, s.reference.as_str())),
    )?;
    let expired_count = expired.len();
    let (rendered, mut protection) = {
        let available = if expired.is_empty() {
            Cow::Borrowed(segments.as_slice())
        } else {
            let missing: HashSet<_> = expired.iter().map(String::as_str).collect();
            Cow::Owned(
                segments
                    .iter()
                    .filter(|s| !missing.contains(s.reference.as_str()))
                    .cloned()
                    .collect(),
            )
        };
        let rendered = render_view(store, session, &available)?;
        let protection = compute_protection(&available, &rendered, settings);
        (rendered, protection)
    };
    protection.protected.extend(expired);
    let mut estimated = 0u64;
    for item in &rendered {
        estimated = estimated.saturating_add(estimate_item_tokens(item));
    }
    estimated = estimated.saturating_add(estimate_text_tokens(GUIDANCE));
    let (tiers, archive_messages, archive_bytes) = store.tier_counts(session, revision)?;
    // Missing originals break positional alignment with the rendered view.
    let compressible = compressible_ranges(
        store,
        session,
        &segments,
        (expired_count == 0).then_some(rendered.as_slice()),
        &protection,
        settings.max_tier,
    )?;
    Ok(ContextStatus {
        session: session.to_owned(),
        revision,
        enabled: settings.enabled,
        window_tokens,
        estimated_view_tokens: estimated,
        expired_messages: expired_count as u64,
        growth_threshold_tokens: settings.growth_threshold_tokens,
        pressure: if window_tokens == 0 {
            0.0
        } else {
            estimated as f64 / window_tokens as f64
        },
        tiers,
        archive_messages,
        archive_bytes,
        protected: protection.protected,
        compressible,
    })
}

fn compressible_ranges(
    store: &Store,
    session: &str,
    segments: &[SegmentRow],
    rendered: Option<&[Value]>,
    protection: &Protection,
    max_tier: u8,
) -> Result<Vec<CompressibleRange>> {
    let protected: HashSet<&str> = protection.protected.iter().map(String::as_str).collect();
    let mut ranges = Vec::new();
    let mut group = Vec::new();
    let mut group_tier: Option<u8> = None;
    for (index, segment) in segments.iter().enumerate() {
        let tier = if protected.contains(segment.reference.as_str()) {
            None
        } else {
            match segment.kind {
                SegmentKind::Message => Some(1),
                SegmentKind::Block => store
                    .block(session, &segment.reference)?
                    .map(|block| (block.tier.as_u8() + 1).min(3))
                    .filter(|tier| *tier <= max_tier),
            }
        };
        if tier != group_tier || group.is_empty() && tier.is_none() {
            if group.len() >= 2 {
                ranges.push(range_of(store, session, &group, group_tier.unwrap_or(1))?);
            }
            group.clear();
            group_tier = tier;
        }
        if tier.is_some() {
            group.push((segment, rendered.and_then(|items| items.get(index))));
        }
    }
    if group.len() >= 2 {
        ranges.push(range_of(store, session, &group, group_tier.unwrap_or(1))?);
    }
    Ok(ranges)
}

/// Only content-bearing fields count toward the kernel character gate.
fn message_chars(value: &Value) -> usize {
    match value {
        Value::String(text) if text.is_ascii() => text.len(),
        Value::String(text) => text.encode_utf16().count(),
        Value::Array(values) => values.iter().map(message_chars).sum(),
        Value::Object(object) => ["text", "content", "output", "arguments", "input"]
            .iter()
            .filter_map(|key| object.get(*key))
            .map(message_chars)
            .sum(),
        _ => 0,
    }
}

fn range_of(
    store: &Store,
    session: &str,
    group: &[(&SegmentRow, Option<&Value>)],
    tier: u8,
) -> Result<CompressibleRange> {
    let mut tokens = 0u64;
    for &(segment, rendered) in group {
        match (segment.kind, rendered) {
            (SegmentKind::Message, Some(item)) => {
                tokens = tokens.saturating_add(estimate_item_tokens(item));
            }
            (SegmentKind::Message, None) => {
                let raw = store
                    .message_json(session, &segment.reference)?
                    .with_context(|| {
                        format!("archived message {} is missing", segment.reference)
                    })?;
                let item: Value = serde_json::from_str(&raw).context("decode archived message")?;
                tokens = tokens.saturating_add(estimate_item_tokens(&item));
            }
            (SegmentKind::Block, _) => {
                let block = store
                    .block(session, &segment.reference)?
                    .with_context(|| format!("context block {} is missing", segment.reference))?;
                tokens = tokens
                    .saturating_add(estimate_text_tokens(&format!(
                        "{} {}",
                        block.topic, block.summary
                    )))
                    .saturating_add(8);
            }
        }
    }
    Ok(CompressibleRange {
        start: group
            .first()
            .map(|(segment, _)| segment.reference.clone())
            .unwrap_or_default(),
        end: group
            .last()
            .map(|(segment, _)| segment.reference.clone())
            .unwrap_or_default(),
        tier: format!("t{tier}"),
        estimated_tokens: tokens,
    })
}
