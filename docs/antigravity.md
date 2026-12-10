# Personal Antigravity provider

Choose AGY in Add Provider or run `codex-mixin --no-tui providers add --preset agy`.
Mixin reuses a local personal login when available. Use `providers reauthorize agy`
to sign in again, or add `--id agy-2` to configure another account. Each account has its
own credentials and its model slugs end in its provider ID.

## Conversation resume

Install the official `agy` CLI on the machine running the gateway. The gateway
looks for it on `PATH` and in standard user and system executable directories.
The conversation store and headless stream were verified with AGY CLI 1.5.20.
[Antigravity CLI installation](https://antigravity.google/docs/install/)

For personal OAuth text requests, Mixin writes prior messages, client tool
calls and their results to a private temporary AGY conversation database. It
starts `agy --resume` with its ID and sends the latest user input over stdin.
The gateway translates AGY's streamed text, token counts and tool calls to the
client's API format. The client executes its own tools and sends their results
in the next request.
[Antigravity CLI headless mode](https://antigravity.google/docs/cli/headless/)

## System prompt

Every request sent to the AGY provider drops the client's system prompt and
carries the Antigravity agent prompt instead, on both the resume and the Gemini
HTTP path and for personal OAuth accounts as well as explicit keys. The
snapshot lives in `src/core/provider/agy/prompts/agent.txt` and is attached
through the provider adapter's wire policy, so no client instructions reach the
model and the conversation database records the replaced text. Refresh the
snapshot when the CLI prompt changes; both transports pick it up. The file is
trimmed to the sections that hold for any client, so the model is never pointed
at Antigravity-only facilities (artifacts, subagents, slash commands, skills,
per-machine MCP servers) that the gateway does not provision.

Mixin's own instructions still reach the model: thread-title requests, context
management guidance and fusion analysis ride with the request instead of being
discarded, and the CLI's tool bridge paragraph is appended to the conversation
database as before. Only the packaged prompt may occupy the system block,
because an upstream prompt cache survives only while that block stays byte
identical and Mixin's per-round notes change every turn; the notes therefore
extend the appended messages, where a longer conversation still reuses the
cached prefix. Token counting for the native Gemini endpoint counts the packaged
prompt, not the client's replaced instructions.

Each turn has a separate profile and workspace. Mixin passes the selected
account's short-lived access token to the CLI, keeps refresh credentials in
its OAuth store, and cleans up the profile after the CLI exits. The gateway
runs up to four AGY CLI turns at a time and allows up to three minutes per turn.

Explicit keys use Gemini HTTP. Personal requests also use Gemini HTTP for
image or file inputs, standalone Google Search, explicit token caps or sampling
settings, structured output, explicit `none` or `off` reasoning, and native
Gemini generation settings. This path preserves the requested settings and
search citations. Messages API calls carry a required `max_tokens` and use the
HTTP path.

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
percentage and optional reset time. Names and windows come from the response.
Missing or invalid measurements produce an error rather than zero/full quota.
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

Login, token refresh, model discovery, catalog, quota and Gemini HTTP requests use the proxy
order: environment variable for the scheme, `ALL_PROXY`, the operating system's
static proxy (macOS and Windows), then direct. Loopback addresses never use the
system proxy. PAC/WPAD scripts and system SOCKS proxies are not supported, and a
system proxy change takes effect after the gateway restarts. The CLI uses its
own network stack for resumed turns.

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

For Gemini models, standalone Responses `web_search` and `web_search_preview`
requests use Gemini HTTP `googleSearch`. Requests with both search and client
functions use the client functions. Grounding sources become Responses URL
citation annotations and completed
`web_search_call` output. UTF-8 grounding byte offsets become character offsets.
Unsupported search options fail explicitly rather than silently losing filters.
A search probe only reports support when the response contains search grounding;
a successful HTTP status alone is inconclusive.

[Gemini Google Search](https://ai.google.dev/gemini-api/docs/google-search/)

## Validation

`cargo test --locked --test agy_dynamic` covers configuration compatibility,
dynamic additions/removals, metadata updates, explicit-key discovery, CLI quota
rows and preservation after refresh failure. `cargo test --locked --test
gemini_regressions` covers search translation and grounding citations.

The ignored `live_agy_account_reports` test directly queries read-only HTTP
endpoints with saved OAuth credentials. It is opt-in and does not establish
that real inference or search succeeded.
