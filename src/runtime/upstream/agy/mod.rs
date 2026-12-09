//! Personal Antigravity transport. Each request owns a private native
//! conversation, model process, and tool registration until its stream ends.

mod history;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, ensure};
use bytes::Bytes;
use futures_util::stream::{self, BoxStream};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdout, Command};
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use uuid::Uuid;

use super::UpstreamAccess;
use crate::error::GatewayError;
use crate::protocol::sse::encode_raw_event;
use crate::provider::{ProviderProtocol, ProviderRuntime, agy, auth};

pub(super) const MAX_WORKERS: usize = 4;
const AGENT: &str = "mixin-gateway";
const MCP_SERVER: &str = "mixin";
const MAX_EVENT_BYTES: u64 = 4 * 1024 * 1024;
const TURN_TIMEOUT: Duration = Duration::from_secs(180);
const EVENT_QUEUE: usize = 16;

const AGENT_FILE: &[u8] = b"---\nname: mixin-gateway\ndescription: Gateway conversation\nmainAgent: true\ntools: []\nskills: []\n---\n";

struct Conversation {
    profile: tempfile::TempDir,
    workdir: PathBuf,
    database: PathBuf,
    id: Uuid,
    prompt: String,
    first_live_step: usize,
}

impl UpstreamAccess {
    pub(crate) fn reserve_agy_warmup(&self) -> Option<OwnedSemaphorePermit> {
        let mut reserved = self.agy_workers.clone().try_acquire_many_owned(2).ok()?;
        let permit = reserved.split(1)?;
        drop(reserved);
        Some(permit)
    }

    pub(crate) async fn send_resumed_gemini(
        &self,
        provider: &ProviderRuntime,
        model: &str,
        request: Value,
        effort: Option<&str>,
    ) -> Result<BoxStream<'static, Result<Bytes, reqwest::Error>>, GatewayError> {
        let permit = self.agy_workers.clone().try_acquire_owned().map_err(|_| {
            GatewayError::UpstreamStatus {
                status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                body: "All personal Antigravity workers are busy".to_owned(),
                content_type: None,
                retry_at: None,
                context: "personal Antigravity transport".to_owned(),
            }
        })?;
        self.send_resumed_gemini_reserved(provider, model, request, effort, permit)
            .await
    }

    pub(crate) async fn send_resumed_gemini_reserved(
        &self,
        provider: &ProviderRuntime,
        model: &str,
        request: Value,
        effort: Option<&str>,
        permit: OwnedSemaphorePermit,
    ) -> Result<BoxStream<'static, Result<Bytes, reqwest::Error>>, GatewayError> {
        let definition = provider.definition();
        agy::require_native_account(definition)?;
        let program = crate::platform::agent_cli::find_command("agy").ok_or_else(|| {
            GatewayError::Upstream(
                "Install Antigravity CLI (agy) to use the personal provider".to_owned(),
            )
        })?;
        let login = auth::agy::personal_token(definition).await?.cli_login()?;
        let tools: Vec<Value> = request["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry["functionDeclarations"].as_array())
            .flatten()
            .map(|tool| {
                json!({
                    "name": tool["name"],
                    "description": tool["description"],
                    "inputSchema": tool["parameters"],
                })
            })
            .collect();
        let names: HashSet<String> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect();
        let registration = if tools.is_empty() {
            None
        } else {
            Some(
                self.claude_code
                    .bridge()
                    .await?
                    .register_history_tools(&tools)?,
            )
        };
        let mcp_url = registration
            .as_ref()
            .map(super::claude_code::HistoryTools::url);
        let mut conversation = tokio::task::spawn_blocking(move || {
            Conversation::create(&login, &request, &tools, mcp_url.as_deref())
        })
        .await
        .context("prepare personal Antigravity conversation")??;
        let mut command = conversation.command(&program, model, effort);
        let mut child = command.spawn().context("start personal Antigravity CLI")?;
        let mut stdin = child.stdin.take().context("missing AGY CLI stdin")?;
        let stdout = child.stdout.take().context("missing AGY CLI stdout")?;
        let prompt = std::mem::take(&mut conversation.prompt);
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE);
        let provider_id = provider.id().to_owned();
        tokio::spawn(async move {
            let _permit = permit;
            let _registration = registration;
            let run = async {
                let mut line =
                    serde_json::to_vec(&json!({"event":"user","message":{"content":prompt}}))?;
                line.push(b'\n');
                stdin.write_all(&line).await?;
                stdin.shutdown().await?;
                drop(stdin);
                conversation.stream(stdout, &names, &sender).await
            };
            let result = tokio::select! {
                () = sender.closed() => Ok(()),
                result = tokio::time::timeout(TURN_TIMEOUT, run) => {
                    result.context("AGY conversation timed out").and_then(|result| result)
                }
            };
            if let Err(error) = result {
                tracing::warn!(%provider_id, phase = %error, "personal Antigravity turn failed");
                let failure = json!({"error":{"message":"Personal Antigravity CLI could not finish the turn"}});
                let _ = sender.try_send(encode_raw_event("message", &failure.to_string()));
            }
            // Wait before removing the profile, including on Windows where
            // the CLI may still have its history and log files open.
            let _ = child.start_kill();
            let _ = child.wait().await;
        });
        Ok(Box::pin(stream::unfold(receiver, |mut receiver| async {
            receiver.recv().await.map(|bytes| (Ok(bytes), receiver))
        })))
    }

    pub(crate) async fn send_gemini_http(
        &self,
        provider: &ProviderRuntime,
        upstream_model_id: &str,
        catalog_slug: &str,
        hash_key: Option<&str>,
        mut payload: Value,
    ) -> Result<reqwest::Response, GatewayError> {
        let native = self
            .gemini_http_headers(provider, upstream_model_id, &mut payload, None)
            .await?;
        let (mut upstream, mut payload) = self
            .send_provider_json_retaining(
                provider,
                ProviderProtocol::GoogleGemini,
                upstream_model_id,
                hash_key,
                native.as_ref(),
                payload,
            )
            .await
            .inspect_err(|error| {
                tracing::error!(
                    provider_id = provider.id(),
                    catalog_slug = %catalog_slug,
                    upstream_model_id = %upstream_model_id,
                    error = %crate::error::format_error_chain(error),
                    "provider gemini generate content request failed before receiving a response"
                );
            })?;
        if upstream.status() == reqwest::StatusCode::UNAUTHORIZED
            && let Some(native) = native.as_ref()
        {
            tracing::warn!(
                provider_id = provider.id(),
                "refreshing Gemini OAuth token after upstream rejected credentials"
            );
            drop(upstream);
            let refreshed_headers = self
                .gemini_http_headers(provider, upstream_model_id, &mut payload, Some(native))
                .await?;
            let (response, retained_payload) = self
                .send_provider_json_retaining(
                    provider,
                    ProviderProtocol::GoogleGemini,
                    upstream_model_id,
                    hash_key,
                    refreshed_headers.as_ref(),
                    payload,
                )
                .await?;
            upstream = response;
            payload = retained_payload;
        }
        if upstream.status() == reqwest::StatusCode::BAD_REQUEST {
            upstream = self
                .handle_gemini_bad_request(provider, upstream_model_id, hash_key, payload, upstream)
                .await?;
        }
        if !upstream.status().is_success() {
            return Err(super::body::response_error(
                upstream,
                format!("provider {} gemini endpoint", provider.id()),
            )
            .await?);
        }
        Ok(upstream)
    }

    async fn gemini_http_headers(
        &self,
        provider: &ProviderRuntime,
        model: &str,
        payload: &mut Value,
        rejected: Option<&reqwest::header::HeaderMap>,
    ) -> anyhow::Result<Option<reqwest::header::HeaderMap>> {
        if provider.uses_code_assist_oauth() {
            let rejected = rejected
                .and_then(|headers| headers.get(reqwest::header::AUTHORIZATION))
                .and_then(|header| header.to_str().ok())
                .and_then(|bearer| bearer.strip_prefix("Bearer "));
            let (project, headers) = provider
                .code_assist_oauth(&self.client, model, rejected)
                .await?;
            payload["project"] = json!(project);
            return Ok(Some(headers));
        }
        if rejected.is_some()
            && let Some(path) = if provider.definition().is_legacy_oauth_instance() {
                crate::provider::auth::agy::resolve_agy_token_path()
            } else {
                provider.definition().owned_oauth_path()
            }
        {
            crate::provider::auth::agy::invalidate_agy_cache(&path).await;
        }
        let headers = self.agy_native_headers(provider).await?;
        if let Some(headers) = headers.as_ref() {
            payload["project"] = json!(self.agy_native_project(provider, headers).await?);
        }
        Ok(headers)
    }

    async fn handle_gemini_bad_request(
        &self,
        provider: &ProviderRuntime,
        upstream_model_id: &str,
        hash_key: Option<&str>,
        payload: Value,
        upstream: reqwest::Response,
    ) -> Result<reqwest::Response, GatewayError> {
        let content_type = upstream
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .cloned();
        let error_text = super::body::read_error_text(upstream).await?;
        if error_text.contains("thought signature") || error_text.contains("thought_signature") {
            tracing::warn!(
                provider_id = provider.id(),
                upstream_model_id = %upstream_model_id,
                "upstream rejected thought signature, retrying with sentinel bypass"
            );
            let mut retry_payload = payload;
            crate::protocol::gemini::sanitize_thought_signatures_in_gemini_payload(
                &mut retry_payload,
            );
            let retry_headers = self
                .gemini_http_headers(provider, upstream_model_id, &mut retry_payload, None)
                .await?;
            self.send_provider_json(
                provider,
                ProviderProtocol::GoogleGemini,
                upstream_model_id,
                hash_key,
                retry_headers.as_ref(),
                retry_payload,
            )
            .await
        } else {
            Err(GatewayError::UpstreamStatus {
                status: reqwest::StatusCode::BAD_REQUEST,
                body: error_text,
                content_type,
                retry_at: None,
                context: format!("provider {} gemini endpoint", provider.id()),
            })
        }
    }
}

impl Conversation {
    fn create(
        login: &[u8],
        request: &Value,
        tools: &[Value],
        mcp_url: Option<&str>,
    ) -> anyhow::Result<Self> {
        let profile = tempfile::Builder::new().prefix("mixin-agy-").tempdir()?;
        let root = profile.path();
        crate::platform::restrict_owner_only_dir(root)?;
        let workdir = root.join("workspace");
        let agents = workdir.join(".agents/agents");
        let gemini = root.join(".gemini");
        let data = gemini.join("antigravity-cli");
        let conversations = data.join("conversations");
        crate::platform::ensure_owner_only_dir(&agents)?;
        crate::platform::ensure_owner_only_dir(&conversations)?;
        let workdir = workdir.canonicalize()?;
        let agent_file = workdir.join(".agents/agents").join(format!("{AGENT}.md"));
        crate::platform::write_owner_only(&agent_file, AGENT_FILE)?;
        crate::platform::write_owner_only(&data.join("antigravity-oauth-token"), login)?;
        let settings = json!({
            "trustedWorkspaces": [workdir],
            "agentMode": "",
            "toolPermission": "request-review",
            "permissions": {
                "deny": ["command(*)", "read_file(*)", "write_file(*)", "read_url(*)"],
                "allow": if mcp_url.is_some() { vec!["mcp(mixin/*)"] } else { Vec::new() },
            },
        });
        crate::platform::write_owner_only(
            &data.join("settings.json"),
            &serde_json::to_vec(&settings)?,
        )?;
        if let Some(url) = mcp_url {
            let config = gemini.join("config");
            crate::platform::ensure_owner_only_dir(&config)?;
            let mcp = json!({"mcpServers":{MCP_SERVER:{"serverUrl":url}}});
            crate::platform::write_owner_only(
                &config.join("mcp_config.json"),
                &serde_json::to_vec(&mcp)?,
            )?;
        }
        let id = Uuid::new_v4();
        let database = conversations.join(format!("{id}.db"));
        let (prompt, first_live_step) = history::write(&database, id, &agent_file, request, tools)?;
        Ok(Self {
            profile,
            workdir,
            database,
            id,
            prompt,
            first_live_step,
        })
    }

    fn command(&self, executable: &Path, model: &str, effort: Option<&str>) -> Command {
        let mut command = Command::from(crate::platform::launcher_command(executable));
        crate::platform::set_tokio_home_env(&mut command, self.profile.path());
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if ["AGY_", "ANTIGRAVITY_", "GEMINI_", "GOOGLE_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            {
                command.env_remove(&key);
            }
        }
        command
            .args([
                "--resume",
                &self.id.to_string(),
                "--agent",
                AGENT,
                "--model",
                model,
            ])
            .args([
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ])
            .args(["--disable-slash-commands", "--print-timeout", "175s"])
            .current_dir(&self.workdir)
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(effort) = effort.and_then(cli_effort) {
            command.args(["--effort", effort]);
        }
        crate::platform::prepare_background_tokio_command(&mut command);
        command
    }

    async fn stream(
        &self,
        stdout: ChildStdout,
        names: &HashSet<String>,
        sender: &mpsc::Sender<Bytes>,
    ) -> anyhow::Result<()> {
        let mut lines = BufReader::new(stdout);
        let mut line = Vec::new();
        let mut initialized = false;
        let mut streamed_text = false;
        let mut usage = Usage::default();
        loop {
            line.clear();
            let size = (&mut lines)
                .take(MAX_EVENT_BYTES + 1)
                .read_until(b'\n', &mut line)
                .await?;
            ensure!(size > 0, "AGY CLI exited before finishing the turn");
            ensure!(
                size as u64 <= MAX_EVENT_BYTES,
                "AGY CLI event exceeds the size limit"
            );
            let event: Value = serde_json::from_slice(&line).context("invalid AGY CLI event")?;
            match event["event"].as_str() {
                Some("init") => {
                    ensure!(
                        event["conversation_id"]
                            .as_str()
                            .and_then(|id| Uuid::parse_str(id).ok())
                            == Some(self.id),
                        "AGY CLI did not resume the requested conversation"
                    );
                    initialized = true;
                }
                Some("step_update") if initialized => {
                    let step = &event["step_update"];
                    if step["state"] == "DONE"
                        && let Some(delta) = step.get("usage").filter(|delta| delta.is_object())
                    {
                        usage.add(Usage::deserialize(delta)?);
                    }
                    match step["step_type"].as_str() {
                        Some("agent_response") => {
                            if let Some(text) =
                                step["text_delta"].as_str().filter(|text| !text.is_empty())
                            {
                                streamed_text = true;
                                send(sender, parts(json!([{"text":text}]))).await?;
                            }
                        }
                        Some("tool")
                            if step["state"] == "ACTIVE"
                                && step["tool_name"] == "call_mcp_tool" =>
                        {
                            let db = self.database.clone();
                            let index = self.first_live_step;
                            let calls = tokio::task::spawn_blocking(move || {
                                history::model_calls(&db, index)
                            })
                            .await??;
                            ensure!(
                                calls.iter().all(|part| part["functionCall"]["name"]
                                    .as_str()
                                    .is_some_and(|name| names.contains(name))),
                                "AGY requested a tool the caller did not offer"
                            );
                            send(sender, parts(json!(calls))).await?;
                            return finish(sender, &usage).await;
                        }
                        Some("tool")
                            if step["state"] == "ACTIVE"
                                && !matches!(
                                    step["tool_name"].as_str(),
                                    Some("manage_task" | "list_resources" | "read_resource")
                                ) =>
                        {
                            anyhow::bail!("AGY requested an unmanaged tool");
                        }
                        _ => {}
                    }
                }
                Some("result") => {
                    let result = &event["result"];
                    ensure!(initialized, "AGY CLI could not initialize the conversation");
                    // Print mode can report SUCCESS with a partial response.
                    ensure!(
                        !matches!(
                            result["finished_reason"].as_str(),
                            Some("print_timeout" | "interrupted" | "error")
                        ),
                        "AGY CLI stopped before finishing the turn"
                    );
                    ensure!(
                        result["status"] == "SUCCESS",
                        "AGY CLI reported a failed turn"
                    );
                    if !streamed_text
                        && let Some(text) =
                            result["response"].as_str().filter(|text| !text.is_empty())
                    {
                        send(sender, parts(json!([{"text":text}]))).await?;
                    }
                    if let Some(total) = result.get("usage").filter(|total| total.is_object()) {
                        usage = Usage::deserialize(total)?;
                    }
                    return finish(sender, &usage).await;
                }
                _ => {}
            }
        }
    }
}

fn cli_effort(effort: &str) -> Option<&str> {
    match effort {
        "minimal" => Some("low"),
        "ultra" => Some("max"),
        "low" | "medium" | "high" | "xhigh" | "max" => Some(effort),
        _ => None,
    }
}

fn parts(parts: Value) -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":parts}}]})
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Usage {
    input_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
    thinking_tokens: u64,
}

impl Usage {
    fn add(&mut self, step: Self) {
        self.input_tokens = self.input_tokens.saturating_add(step.input_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(step.cache_read_tokens);
        self.output_tokens = self.output_tokens.saturating_add(step.output_tokens);
        self.thinking_tokens = self.thinking_tokens.saturating_add(step.thinking_tokens);
    }
}

async fn finish(sender: &mpsc::Sender<Bytes>, usage: &Usage) -> anyhow::Result<()> {
    send(
        sender,
        json!({
            "candidates":[{"finishReason":"STOP"}],
            "usageMetadata": {
                "promptTokenCount": usage.input_tokens.saturating_add(usage.cache_read_tokens),
                "cachedContentTokenCount": usage.cache_read_tokens,
                "candidatesTokenCount": usage.output_tokens.saturating_sub(usage.thinking_tokens),
                "thoughtsTokenCount": usage.thinking_tokens,
            },
        }),
    )
    .await?;
    sender
        .send(encode_raw_event("message", "[DONE]"))
        .await
        .context("AGY response stream closed")
}

async fn send(sender: &mpsc::Sender<Bytes>, event: Value) -> anyhow::Result<()> {
    sender
        .send(encode_raw_event("message", &event.to_string()))
        .await
        .context("AGY response stream closed")
}
