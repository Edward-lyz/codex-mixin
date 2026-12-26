# Claude Code provider

Mixin runs the official Claude Code CLI for subscription requests. Install and
sign in to `claude` on the gateway machine to use the default provider:

```sh
codex-mixin --no-tui providers add --preset claude-code
```

To route requests through another Claude account, create a setup token with
`claude setup-token`, then add a provider with its own ID and that token:

```sh
codex-mixin --no-tui providers add --preset claude-code --id work --key @env:CLAUDE_CODE_OAUTH_TOKEN
```

Set `CLAUDE_CODE_OAUTH_TOKEN` in the gateway environment before running the
command, or paste the setup token into the Key field in Add Provider. The
account's models use the `-work` suffix, for example `sonnet-work`; selecting
that model suffix pins requests to the `work` provider.

Providers with an ID other than `claude-code` use a private CLI profile at
`oauth/claude-code/<id>` next to Mixin's config file, so their authentication
state stays separate from the default Claude profile and other added
providers. Removing such a provider also removes its private profile. A named
provider without a setup token stays isolated from the default login and
rejects requests until a token is saved. The default `claude-code` provider
keeps using the CLI's existing default profile even when it holds a setup
token, including one saved by discovery.

A new private profile is created with a minimal `.claude.json` that records
completed onboarding, so the CLI's one-time theme picker does not appear and
the gateway's first message reaches the prompt directly. Files already present
in the profile are left untouched. If the gateway still reports that the
profile has not finished its first-run onboarding, complete the CLI's
onboarding once for that profile:

```sh
CLAUDE_CONFIG_DIR="$HOME/.codex-mixin/oauth/claude-code/work" claude
```

Mixin can also discover an existing local Claude Code login. Interactive
`/login` state remains attached to the default CLI profile, and a setup token
discovered from the gateway environment is stored on the discovered
`claude-code` provider, which continues to use that default profile.

## Plan allowance

`codex-mixin --no-tui quota --provider claude-code --json` reports the
five-hour and weekly measurements received with Claude replies. Each
window keeps its own capture time. A partial reply retains an older window
only when the account matches and the reset is still ahead. After a reset,
the next measurement appears with a new reply. Changing accounts or setup
tokens also requires a fresh reading. Without an account ID, rotating the
login's refresh token invalidates the prior snapshot. Mixin stores only an
identity fingerprint with the measurements. An unidentifiable login cannot
reuse an allowance snapshot. The quota command sends no prompt.

## Cache warmup

Session keepalive is available per provider and is off by default. Once enabled,
the gateway replays a successful request's prefix with a short request to
reply `OK` every 240 seconds, for up to 1,200 seconds from the real request's
start. Claude warmup uses a separate CLI conversation. Cache misses stop
warmup until the next real request.

Configure the interval and duration in the provider form, or run

```sh
codex-mixin --no-tui providers update work --cache-warmup true --cache-warmup-interval-seconds 240 --cache-warmup-max-duration-seconds 1200
codex-mixin --no-tui providers warmup --json
```

Warmup requests appear in the regular usage ledger with client
`cache-warmup`. The status command shows active sessions, cache read tokens
and any stopped or failed requests.
