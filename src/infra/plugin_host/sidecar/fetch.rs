//! Provider-owned transport. Keep the same sidecar alive while the consumer
//! pulls bytes. The token is issued by this host, never chosen by a plugin.
use super::{LoadedPlugin, SidecarLease, SidecarPool, StdinItem, negotiated};
use anyhow::{Context, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;

// A read is a single frame, well below the four MiB RPC limit after base64.
// Backpressure is one outstanding read per Response, never a background queue.
const CHUNK_LIMIT: usize = 64 * 1024;
// Check the registry on the same cadence as live reload, including while a
// plugin is waiting on a stalled upstream. Avoid per-token filesystem I/O.
const REVISION_POLL: Duration = Duration::from_secs(1);

pub(crate) struct FetchRequest<'a> {
    pub url: &'a reqwest::Url,
    pub model: &'a str,
    pub body: &'a Value,
    pub timeout: Duration,
    pub idle: bool,
    pub context: Value,
    pub account: Option<&'a str>,
}

struct Reader {
    lease: SidecarLease,
    owner: Arc<(PathBuf, LoadedPlugin)>,
    next_check: Instant,
    deadline: Option<Instant>,
    timeout: Duration,
    id: String,
    account: Option<String>,
    done: bool,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.close();
    }
}

impl Reader {
    fn close(&mut self) {
        if !self.done {
            let line =
                json!({"jsonrpc":"2.0","method":"provider.fetch_close","params":{"id":self.id}})
                    .to_string();
            let _ = self
                .lease
                .handle()
                .stdin
                .try_send(StdinItem::Notification(line));
            self.done = true;
        }
    }
    async fn current(&self) -> anyhow::Result<()> {
        let owner = Arc::clone(&self.owner);
        let account = self.account.clone();
        tokio::task::spawn_blocking(move || {
            owner.1.check_current(&owner.0)?;
            if let Some(account) = account {
                super::super::store::resolve_seat(&owner.0, &owner.1, "provider.fetch", &account)?;
            }
            Ok(())
        })
        .await?
    }

    async fn pull(&mut self, params: Value) -> anyhow::Result<Value> {
        if Instant::now() >= self.next_check {
            self.current().await?;
            self.next_check = Instant::now() + REVISION_POLL;
        }
        let timeout = self.deadline.map_or(self.timeout, |end| {
            end.saturating_duration_since(Instant::now())
        });
        ensure!(!timeout.is_zero(), "plugin fetch timed out");
        let read = self
            .lease
            .handle()
            .call("provider.fetch_read", params, timeout, None);
        tokio::pin!(read);
        loop {
            tokio::select! {
                biased;
                _=tokio::time::sleep_until(self.next_check)=>{
                    self.current().await?;
                    self.next_check=Instant::now()+REVISION_POLL;
                },
                result=&mut read=>return result,
            }
        }
    }

    async fn read(mut self) -> anyhow::Result<Option<(Bytes, Self)>> {
        let params = json!({"call_id":uuid::Uuid::new_v4().to_string(),"input":{"id":self.id,"limit":CHUNK_LIMIT}});
        let result = self.pull(params).await?;
        if result["done"] == true {
            self.done = true;
            return Ok(None);
        }
        let encoded = result["chunk"]
            .as_str()
            .context("missing plugin stream chunk")?;
        ensure!(
            encoded.len() <= CHUNK_LIMIT.div_ceil(3) * 4,
            "oversized plugin stream chunk"
        );
        let bytes = STANDARD
            .decode(encoded)
            .context("invalid plugin stream chunk")?;
        ensure!(
            !bytes.is_empty() && bytes.len() <= CHUNK_LIMIT,
            "invalid plugin stream size"
        );
        Ok(Some((Bytes::from(bytes), self)))
    }
}

impl SidecarPool {
    pub(crate) async fn provider_fetch(
        &self,
        root: &Path,
        plugin: &LoadedPlugin,
        request: FetchRequest<'_>,
    ) -> anyhow::Result<reqwest::Response> {
        let FetchRequest {
            url,
            model,
            body,
            timeout,
            idle,
            context,
            account,
        } = request;
        let deadline = (!idle).then(|| Instant::now() + timeout);
        const METHOD: &str = "provider.fetch";
        plugin.check_current(root)?;
        negotiated::authorize(plugin, METHOD)?;
        ensure!(
            plugin
                .activation()?
                .upstream_origins
                .contains(&crate::plugin::negotiation::origin(url.as_str(), false)?),
            "provider origin is not granted"
        );
        let id = uuid::Uuid::new_v4().to_string();
        let lease = self.acquire(root, plugin).await?;
        let mut input = json!({
            "id":id,"method":"POST","url":url.as_str(),"model_id":model,"body":body,"context":context,
        });
        if let Some(account) = account {
            input["account_ref"] = json!(account);
        }
        let scope = negotiated::scope(METHOD, &input)?;
        let mut observed = None;
        if let Some(account) = account {
            let seat = super::super::store::resolve_seat(root, plugin, METHOD, account)?;
            if seat
                .snapshot
                .expires_at_ms
                .is_some_and(|at| at <= crate::plugin_host::now_ms().saturating_add(60_000))
                && plugin.allows("auth.refresh@1")
                && plugin.credential_keys("auth.refresh")?.contains(&seat.key)
            {
                self.refresh_seat(root, plugin, account, &seat, "expiring")
                    .await?;
            }
            observed = Some(super::super::store::resolve_seat(
                root, plugin, METHOD, account,
            )?);
        }
        let retry_input = account.map(|_| input.clone());
        let params = negotiated::envelope(root, plugin, METHOD, input)?;
        let call_id = params["call_id"]
            .as_str()
            .context("missing fetch call id")?
            .to_owned();
        let mut reader = Reader {
            lease,
            id,
            account: account.map(str::to_owned),
            done: false,
            owner: Arc::new((root.to_owned(), plugin.clone())),
            deadline,
            timeout,
            next_check: Instant::now() + REVISION_POLL,
        };
        if let Some(seat) = &observed {
            ensure!(
                seat.snapshot
                    .expires_at_ms
                    .is_none_or(|at| at > crate::plugin_host::now_ms()),
                "account seat credential is expired"
            );
        }
        let mut head = reader
            .lease
            .handle()
            .call(
                METHOD,
                params,
                timeout,
                Some(super::CallBinding {
                    id: &call_id,
                    scope: &scope,
                    cli_progress: None,
                }),
            )
            .await?;
        if head["status"] == 401
            && let Some((account, seat)) = account.zip(observed.as_ref())
            && let Some(mut input) = retry_input
            && plugin.allows("auth.refresh@1")
            && plugin.credential_keys("auth.refresh")?.contains(&seat.key)
        {
            self.refresh_seat(root, plugin, account, seat, "auth_rejected")
                .await?;
            let retry_id = uuid::Uuid::new_v4().to_string();
            input["id"] = json!(retry_id);
            let params = negotiated::envelope(root, plugin, METHOD, input)?;
            let call_id = params["call_id"]
                .as_str()
                .context("missing fetch call id")?
                .to_owned();
            let timeout = deadline.map_or(timeout, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            reader.close();
            reader.id = retry_id;
            reader.done = false;
            head = reader
                .lease
                .handle()
                .call(
                    METHOD,
                    params,
                    timeout,
                    Some(super::CallBinding {
                        id: &call_id,
                        scope: &scope,
                        cli_progress: None,
                    }),
                )
                .await?;
        }
        plugin.check_current(root)?;
        let status = head["status"]
            .as_u64()
            .filter(|n| (200..=599).contains(n))
            .context("invalid plugin fetch status")?;
        let mut response = axum::http::Response::builder().status(status as u16);
        // Response metadata is consumed by the protocol adapter. Never forward
        // arbitrary headers such as cookies, transfer encoding or redirects.
        for name in ["content-type", "retry-after", "x-request-id"] {
            if let Some(value) = head["headers"][name].as_str() {
                response = response.header(name, value);
            }
        }
        let body =
            reqwest::Body::wrap_stream(futures_util::stream::try_unfold(reader, Reader::read));
        Ok(response.body(body)?.into())
    }
}
