---
name: mixin-troubleshooting
description: Diagnose Codex Mixin gateway, provider, plugin, or Desktop failures. Use for Mixin not starting, requests failing, missing models, WorkBuddy sign-in, plugin details crashing, or Node runtime errors. 排查 Mixin 网关、供应商、插件和桌面端故障。
---

# Codex Mixin troubleshooting

Use the same Mixin binary as the failing surface. With Mixin Desktop, the CLI is beside the desktop executable. On macOS it is `Contents/MacOS/codex-mixin` inside the app bundle. Identify the first failing layer before editing settings or restarting a service.

```sh
codex-mixin --version
codex-mixin --no-tui interface --json
codex-mixin --no-tui service status --json
codex-mixin --no-tui service logs --lines 100
```

Use `interface.paths` to locate the active config, state and logs. An unconfigured instance may report missing provider configuration, and `service logs` reports a missing file before the gateway has written one. When comparing terminal and Desktop behavior, confirm that the two processes are using the same binary and configuration. Keep auth headers, tokens, cookies, and request bodies out of shared excerpts.

## Isolate the failure

- **Gateway or route** — Look up the failing timestamp or request ID in the gateway log. Check `codex-mixin --no-tui provider list --json` for the provider ID, whether it is enabled, and its selected models. Compare the requested model with the client-facing model list. Separate local routing failures from upstream authentication, quota, and protocol errors using the recorded status and error.
- **Plugin or Desktop** — Run `codex-mixin --no-tui plugin status --json`. Record the plugin version, enabled state, and reported Node version. Reproduce plugin details through `codex-mixin --no-tui plugin view --id PLUGIN_ID --slot plugin_detail --json` when the plugin declares that slot. A failed CLI view points to the plugin or its runtime. A working view with a desktop-only crash points to the desktop log or OS crash report. Read those logs or use a separate app instance when the user wants to keep their foreground app untouched.
- **WorkBuddy** — Check `codex-mixin --no-tui plugin config get --id workbuddy-proxy --json` for the region, local-session setting, and configured secret names. If the detail view says the desktop session is encrypted, use the official **Browser Sign-in** action with the correct region and let the user confirm the account in their browser. Model discovery depends on the credentials accepted by WorkBuddy. Compare context size against the upstream model metadata and the synced model catalog.
- **Runtime or packaging** — Desktop ships Node next to the CLI under `node-runtime`. The standalone CLI resolves Node.js 18 or newer from `PATH`. Compare `plugin status` for the packaged CLI and the shell CLI before changing the system runtime.

When reproducing with temporary data, set a separate `CODEX_GATEWAY_CONFIG`, `CODEX_GATEWAY_RUNTIME_FILE`, `CODEX_GATEWAY_DAEMON_FILE`, and unique `CODEX_GATEWAY_SERVICE_ID`. Use an unused loopback port if starting a gateway. Isolate `HOME` (or `USERPROFILE` on Windows) and `CODEX_HOME` when an operation can read or write agent or provider credentials. Also redirect any client-specific profile overrides set in the environment.

Verify the fix by rerunning the smallest command or interaction that originally failed. Read-only diagnosis can run against the active setup. Sign-in, daily check-in, model sync, service restart, or active ModelTrace probes change state or use provider quota, so run them when the user's request calls for them. Report the observed failure, the change or next action, and the verification result.
