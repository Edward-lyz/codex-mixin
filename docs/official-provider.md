# Official OpenAI provider

Core discovers a virtual `official` provider from valid ChatGPT OAuth
credentials. No manual provider entry or managed Codex installation is needed.
`providers list --json` is read-only and does not create Mixin or Codex
configuration. API-key-only and managed placeholder auth files are not treated
as ChatGPT OAuth sessions. Account metadata and access-token expiry are
checked locally. Listing makes no request to verify a subscription or renew
a token.

The default follows the active Codex login in `auth.json`, or the account-specific
macOS Codex Keychain record when file storage is absent. An existing Mixin
account for that identity keeps its own credentials. With no active Codex
login, Mixin can use its own main login. Other platforms support file discovery
and independent browser login. Native credential-store import there is not yet
implemented. Credential-store errors are explicit, and no store is enumerated.

To add an independent ChatGPT account, choose OpenAI (ChatGPT OAuth) in
Add Provider and enter a name, or run
`codex-mixin --no-tui provider add --preset openai --display-name Work`.
If available, the generated ID is `work`; its models use the `-work` suffix,
for example `gpt-5.5-work`. Use `--id` to specify the ID explicitly.
Sign in to a different account or workspace; a private browser window can help select it.
The `official` alias follows the default account. A named provider that matches
the active Codex login keeps its model suffix and can also serve bare model IDs.
To sign into an existing account again, use **Re-authorize** on that provider
or run `codex-mixin --no-tui provider reauthorize work`. Use `official` to
reauthorize the default provider, or `setup --preset openai` to set up the
default account when it does not exist.
The CLI opens the authorization page and waits on the official loopback
callback at `localhost:1455/auth/callback`. It validates state and uses PKCE.
Failure to bind the port is explicit. The attempt uses the configured timeout;
the terminal also shows the authorization URL for manual browser opening.
Login requires a browser able to reach the machine's loopback callback.

Mixin saves independent login credentials privately in its own OAuth directory,
not in Codex's login file. Owned sessions renew tokens under a bounded
cross-process credential lock. A Mixin login without a refresh token can use
its access token until it expires, including the final five minutes. Cached
request headers expire with the token.

Imported official sessions remain read-only:
Mixin uses their current access token but does not rotate their refresh token.
If an imported token expires before the official app renews it, the request
fails with instructions to refresh the official session or sign in independently
through Mixin. This avoids invalidating another application's refresh token.

## Checking a login

Run `codex-mixin --no-tui providers list` to see the recovery command for an
affected provider. Add `--json` to read `binding_state`, `oauth_binding_source`
and `codex_primary_account`. On the `official` row, `instance_id` identifies the
underlying provider. Use that ID when recovering a specific account after a switch.

| `binding_state` | What to do |
| --- | --- |
| `ready` | The login matches. Mixin can attempt renewal for an expired Mixin-owned token with a refresh token. Opaque tokens have no locally known expiry. |
| `access_token_expired` | Renew the external login in Codex, or sign in to the same account with `codex-mixin --no-tui providers reauthorize <instance-id>`. Mixin-owned accounts without a refresh token need the same command. |
| `credential_missing` | Sign back into the account. A stored account ID alone cannot authorize requests. |
| `account_changed` or `account_unverified` | Switch back to the original account in Codex for an external login, or reauthorize the affected provider. |
| `unreadable` | Check access to the saved login and retry the list command. |

The next listing reflects a renewed or restored login. Checking these states
does not change the provider's model selection or save a new account.

## Model discovery

When authenticated, model refresh uses the account's native Codex models API.
Account-bound caches are rejected after an account change. A local Codex model
cache can supply initial metadata, and the public repository remains available
for catalog preparation without a login. Real inference always validates auth.

The account directory uses `official-models.json`. Public build templates use
`official-template.json` and never replace that directory. Model differences
are compared only within one account and source. Source or account changes
establish a baseline instead of producing model-retirement notifications.
Missing IDs retain their selection intent; availability does not prove that
OpenAI retired a model. Public-template fetch failures can reuse validated
account metadata in memory, without writing it back as a public directory.
Quota uses the native usage API and renders remaining percentages and reset
times through the common CLI quota contract; neither path launches Codex CLI.

The presets are declared by `interface --json`; macOS, Windows and the
Web panel invoke the same `providers add` command. Authorization defaults to
120 seconds and can be changed with `--oauth-timeout-seconds` (1–300 seconds)
or the Add Provider form. Closing an external page does not deliver a cancel
callback. Cancel in the form or use Ctrl-C in the CLI. Cancellation stops only
this operation and releases the callback listener, not the foreground app.
Login failure after credentials have been saved reports the failing stage and
`committed: true`. Browser authorization still requires user interaction.

## Scheduled allowance requests

OpenAI and AGY providers can send a short request at selected local times to trigger
its allowance window. Scheduling is disabled by default. Choose an enabled
upstream model and one or more `HH:MM` times in the provider form, or run

```sh
codex-mixin --no-tui providers update work --quota-warmup true --quota-warmup-times 09:00,14:00 --quota-warmup-model gpt-5.5
codex-mixin --no-tui providers warmup --json
```

The gateway must be running at the scheduled time. Times use the gateway
machine's local timezone. Each account and local time slot is claimed before
sending, so restarting the gateway preserves duplicate prevention. Request
usage is recorded in the regular ledger, and warmup status includes the model,
time slot and completion or error state.

References: [OpenAI authentication documentation](https://learn.chatgpt.com/docs/auth),
[official callback/PKCE implementation](https://github.com/openai/codex/blob/main/codex-rs/login/src/server.rs),
[official credential storage](https://github.com/openai/codex/blob/main/codex-rs/login/src/auth/storage.rs),
[CC Switch native model API](https://github.com/farion1231/cc-switch/blob/main/src-tauri/src/services/codex_oauth_models.rs).

Validation uses temporary homes and configuration paths. `tests/oauth_discovery.rs`
checks discovery, account-bound models and absence of configuration writes.
Callback tests verify that another session's state cannot consume the callback.
Real browser authorization and real provider access remain separate manual checks.
