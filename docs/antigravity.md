# Personal Antigravity provider

Choose AGY in Add Provider or run `codex-mixin --no-tui providers add --preset agy`.
Mixin reuses a local personal login when available. Use `providers reauthorize agy`
to sign in again, or add `--id agy-2` to configure another account. Each account has its
own credentials and its model slugs end in its provider ID.

## Conversation resume

Install the official `agy` CLI on the machine running the gateway. The gateway
looks for it on `PATH` and in standard user and system executable directories.
The terminal UI transport and conversation store were verified with AGY CLI 1.6.0 and 1.6.1.
[Antigravity CLI installation](https://antigravity.google/docs/install/)

Each provider account gets an isolated HOME under Mixin's profile directory that
holds the CLI login file, settings, onboarding state and one workspace per
instructions text. The client's system instructions are scrubbed (framework
names replaced, wrapper blocks removed) and written to the workspace's
`AGENTS.md` (plus `GEMINI.md` for overflow); the CLI loads them as its user
rules and builds the rest of the request itself: native system prompt, tools,
labels, session id and generation config. Mixin never sends a model HTTP request
for this provider.

Every client thread keeps one resident terminal UI process (`agy --resume
<cascade>`), driven through a PTY with a fixed terminal size and the account's
environment. The gateway writes the client's normalized history into the CLI's
SQLite conversation store, submits the latest user input through the terminal,
and polls the store for planner rows. Text deltas, function calls, token usage
and finish reason are translated to the client's API format. The client's tools
are exposed to the model through a loopback MCP server whose tool names and
descriptions are neutral; the CLI prefixes them with `mcp_devtools_`. When the
model calls a client tool the response ends with that function call, the process
stays parked inside the MCP request, and the next client request's tool result
answers it so the same process continues. Idle processes are reused per thread
and reaped after 20 minutes or when more than four are idle.

The gateway runs up to four AGY CLI turns at a time and allows three minutes
for model generation. While the client runs a tool or waits for approval, the
gateway parks the process. The loopback server's
[`timeoutSeconds`](https://antigravity.google/docs/mcp#mcp-server-timeouts)
covers the 20-minute idle window plus one minute for the cleanup sweep.
This keeps a long tool call from hitting the CLI's default three-minute limit.

The bridge tracks each HTTP call from arrival, even before its planner row
appears. If the CLI closes the request or [cancels its JSON-RPC id](https://modelcontextprotocol.io/specification/2025-06-18/basic/utilities/cancellation),
the CLI can start generating again before the client finishes. The gateway
therefore retires the entire resident process, including sibling MCP calls
in the same batch. A new process resumes from the client's completed results,
matched by call id even when they arrive in reverse order. The client does
not need to repeat the tools. Results that arrive before their HTTP calls
stay queued.

A cold start charges the device only after the CLI is ready. If cancellation
races a budget reservation, the gateway checks whether the debit committed
and reuses it for the replacement. A changed toolset, instructions, model or
history also starts a new conversation. A thread's conversation database is
removed when its process is stopped.

## Request parameters

The CLI chooses `generationConfig`. `max_output_tokens` is accepted as an
advisory cap (the CLI still owns the real budget); explicit `temperature`,
`top_p`, `top_k`, structured output (`responseMimeType`) or file URIs fail
with a clear 400 instead of being silently dropped. User images are written
into the AGY conversation store as user-input media. The directory's
`(model, effort)` variants are folded into one base model (the variant ids
stay as aliases); `reasoning.effort` is clamped to the nearest level the model
offers (never above the request; below uses the lowest level), and models
without effort variants ignore the effort. `none`/`off` cannot disable
thinking in the CLI, so Mixin picks the lowest effort variant the catalogue
offers (or the model's default when it has no variants). Standalone Google
Search requests use the CLI's native search tool. Explicit provider API keys
are not supported for this personal provider; they fail with an explicit
error.

`thinkingConfig` and `candidateCount` are accepted but the CLI decides the
thinking level and returns a single candidate.

Client instructions that fit in the two workspace rules files are written to
`AGENTS.md` and `GEMINI.md`. A longer instruction set keeps the first 48,000
bytes there and prepends the remainder to the first user message so the CLI's
rules budget does not truncate it. The gateway raises the CLI's auto-compaction
threshold to 95% of the model context window (`AGY_CLI_AUTO_COMPACT_OVERRIDE`),
because the CLI's summarization hook expects native per-turn generator
metadata that injected conversation stores do not carry. Before resuming or
submitting a turn, the gateway adds the chat model family to the last
generation metadata when the CLI omitted it, so a tool-result continuation
does not trigger the same hook.

## Models and refresh

The AGY preset starts without seed models. `providers discover <id>` directly
calls `v1internal:fetchAvailableModels`. OAuth authentication, token renewal,
project discovery, model discovery and quota reporting are handled by Mixin.
For native OAuth, `loadCodeAssist` resolves the account's Cloud Code project.
If that successful response has no usable project, core queries
`listCloudAICompanionProjects` with the same credentials. Both responses accept
the native project field aliases, nested project IDs and account project lists.
Only a real, nonempty project from those responses is cached by endpoint and
credential and shared with inference/probes. Failed discovery is not cached;
authentication, HTTP and invalid-response errors remain errors. Mixin does not
invent a project ID or automatically onboard an account. If both reports have
no project, complete the personal account's onboarding. Explicit provider keys
use their own credentials.

The running gateway refreshes enabled AGY providers every 15 minutes. Failures
back off to that interval and retain the last successful catalog, timestamp
and selection, with `models_refresh_error` describing the failure. A valid empty
catalog removes routable models. Missing selected IDs remain selected so their
selection returns if the upstream ID reappears. Subsequent additions are shown
as new models and are not automatically selected. Context overrides survive
model removal. Unknown capabilities and token limits remain unknown.

For compatibility with installed CLIs, configuration continues to store
`model_source.kind = static`. Core dispatches dynamic discovery using the AGY
preset ID. It also reads the transient development tag `antigravity`, but never
writes it. Loading configuration does not reset the refresh timestamp.
Older binaries can parse the configuration but retain their older behavior.

## Quota and credentials

`quota --provider <id> --json` directly calls
`v1internal:retrieveUserQuotaSummary`. It returns one row per measured
bucket, including upstream bucket ID, label, `unit: percent`, remaining
percentage and optional reset time. Disabled buckets are skipped. A bucket
without a display name uses its window or ID. The `5h` and `weekly` windows
provide a duration. Unrecognized windows keep an unknown duration.
Missing or invalid measurements in active buckets produce an error.
Explicit provider keys use their own credentials for quota as well as models.
Custom quota URLs continue through the existing parser.

## Automatic discovery

Mixin also adopts a signed-in personal AGY account and a Kiro login without any
`providers add`. Discovery only reads the existing login files (no network, no
writes to those files). Starting the gateway saves the account as an ordinary
provider (`agy`, `kiro`) and refreshes its model directory; `providers list`
stays read-only and shows such an account as `"source": "auto_discovered"` with
`last_model_refresh_error` set to `model directory pending refresh` until the
first refresh succeeds. A provider you configured for the same preset always wins,
even when disabled. If the id `agy` or `kiro` already belongs to a different
provider, discovery stops with an explicit error. Removing an auto-discovered
provider records an ignore marker so it does not return; `providers add` for that
preset clears the marker. Switching the signed-in account resets the old model
directory. Loading a configuration with a retired Business provider removes
that provider from the catalog and disables routes that reference its models.

## Network

Login, token refresh, model discovery, catalog, quota and non-AGY Gemini HTTP requests use the proxy
order: environment variable for the scheme, `ALL_PROXY`, the operating system's
static proxy (macOS and Windows), then direct. Loopback addresses never use the
system proxy. PAC/WPAD scripts and system SOCKS proxies are not supported, and a
system proxy change takes effect after the gateway restarts. The AGY CLI uses its
own network stack for model turns.

Browser login uses PKCE, a random state and a loopback callback. It defaults
to 120 seconds and supports `--oauth-timeout-seconds` (1–300). Cancel in the
form or use Ctrl-C in the CLI to stop waiting. Tokens are stored privately in Mixin's
OAuth directory, next to its configuration, and renewed without running a CLI.
Legacy personal OAuth files can still be read. A newly signed-in native account clears
old native AGY model directories while preserving selection intent; explicit-key
providers keep their independent directory. Each native request is restricted
to the supported Google HTTPS hosts. HTTP output and request duration are bounded.

AGY catalog refresh and model selection do not automatically run capability
probes. Explicit `providers probe` requests can consume quota. Native account
probe results are not reused across sessions because reports do not expose a
stable account identifier. Explicit-key probe caches include the key fingerprint.

## Search

For the personal AGY provider, web search runs through the CLI's native search
tool. For the other Gemini-protocol providers, standalone Responses
`web_search` and `web_search_preview` requests use Gemini HTTP
`googleSearch`; requests with both search and client functions use the client
functions. Grounding sources become Responses URL
citation annotations and completed
`web_search_call` output. UTF-8 grounding byte offsets become character offsets.
Unsupported search options fail explicitly rather than silently losing filters.
A search probe only reports support when the response contains search grounding;
a successful HTTP status alone is inconclusive.

[Gemini Google Search](https://ai.google.dev/gemini-api/docs/google-search/)

## Validation

`cargo test --locked --test agy_resume` covers the terminal UI transport:
history injection, rule scrubbing, resident process reuse, the client tool
bridge, incremental streaming, conversation rebuilds and explicit rejection of
unsupported generation options. `cargo test --locked --test agy_dynamic` covers
configuration compatibility, dynamic additions/removals, metadata updates,
explicit-key discovery, CLI quota rows and preservation after refresh failure.
`cargo test --locked --test gemini_regressions` covers search translation and
grounding citations for the HTTP Gemini path.

The ignored `live_agy_account_reports` test directly queries read-only HTTP
endpoints with saved OAuth credentials. It is opt-in and does not establish
that real inference or search succeeded.
