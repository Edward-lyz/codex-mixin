---
name: mixin-troubleshooting
description: Diagnose Codex Mixin end to end, from agent or Desktop setup through the local gateway to provider authentication, model routing, streaming, context, and usage. Use when Mixin will not start, a connected client or model fails, requests behave unexpectedly, or an app or plugin is broken. 排查整个 Mixin，从客户端接入、网关和模型路由到上游响应、用量和桌面端。
---

# Troubleshoot Codex Mixin

Start with one reproducible symptom. Record its time, client surface, requested model, and the error or request ID if available. Identify which executable and config the failing surface uses. The CLI bundled with Desktop is beside its desktop executable, under `Contents/MacOS/` on macOS. A shell and a running gateway can report different versions.

```sh
codex-mixin --version
codex-mixin --no-tui interface --json
codex-mixin --no-tui service status --json
codex-mixin --no-tui doctor --quick --json
```

Use `interface.paths` for the actual config, state, and logs. `doctor --quick` checks cached provider information and the local gateway. Read its individual checks even when the command exits successfully. Use `service logs --lines 100` when the failure requires gateway log evidence. A new profile can lack both provider config and a log file.

Follow the failing boundary and open the relevant reference:

- **Client → gateway** — When launch, connection, login, discovery, or one client's behavior fails, check the actual client profile against the live listener and authentication. See [gateway and client integration](references/gateway-and-clients.md).
- **Gateway → route → upstream → response** — When the listener is reachable but a model fails, routes unexpectedly, streams incorrectly, or reports unexpected context or usage, compare the live catalog, selected target, and the failing request. See [requests, models and providers](references/requests-and-models.md).
- **Desktop, Web panel or plugin** — When the management surface is failing, reproduce the same operation through its bundled CLI before inspecting the UI. See [Desktop, Web and plugins](references/desktop-and-plugins.md).

For a separate reproduction, use temporary `CODEX_GATEWAY_CONFIG`, `CODEX_GATEWAY_RUNTIME_FILE`, and `CODEX_GATEWAY_DAEMON_FILE`, a unique `CODEX_GATEWAY_SERVICE_ID`, and an unused loopback port. Isolate `HOME` (`USERPROFILE` on Windows), `CODEX_HOME`, and relevant client profile overrides when reproducing client or provider integration. Use logs or an isolated app copy if the user needs the foreground app left alone.

Keep credentials, browser authorization state, and request bodies out of shared excerpts. Choose account actions, configuration apply, restart, and live provider probes according to the evidence and the user's request. Verify the smallest failed operation again, then verify the original client path. Report the failing boundary, evidence, what changed, and what remains unverified.
