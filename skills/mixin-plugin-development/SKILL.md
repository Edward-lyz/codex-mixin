---
name: mixin-plugin-development
description: Build, install, and validate a local native Codex Mixin plugin. Use to create a plugin manifest, implement a Node stdio action, provider or probe, configure declarative rules, or iterate on a local plugin without publishing it. 开发、安装和验证本地 Mixin 插件。
---

# Develop a local Codex Mixin plugin

Choose the runtime from the requested behavior. Use `declarative` for Mixin's built-in redaction, stream guard, and model health rules. Use `node_stdio` for JavaScript handling, upstream provider or quota discovery, and active probes. Node.js plugins reuse `CODEX_MIXIN_NODE` or system Node.js 18+ on `PATH`, and automatically download a SHA-256 verified Node.js LTS binary into `<plugin_root>/runtime/node/` on demand when none is installed locally.

## Build and run a local plugin

1. Create a source directory with `mixin-plugin.json` at its root. Use `schema_version: 1`, a unique lowercase plugin ID, a version, at least one `kind`, and the intended runtime. For `node_stdio`, set `runtime.entry` to a relative source file. Start from [the bundled hello example](assets/hello-mixin/mixin-plugin.json) and its [Node entry point](assets/hello-mixin/index.mjs) when a CLI action and detail card are enough to verify the integration.
2. Implement only the methods your manifest uses. Each stdin line is a JSON-RPC 2.0 request with `id`, `method`, and `params`. `params` carries the plugin settings and its authorized secrets separately from `params.payload`. Return one JSON-RPC response with the same ID. Send diagnostics to stderr and keep stdout for replies. Bundle production dependencies into the distributable source, since the installer skips `node_modules` and rejects symlinks.
3. Use a temporary `CODEX_GATEWAY_CONFIG` when testing outside an explicitly requested live install. The plugin registry and its secret store are relative to that file. For a gateway test, also isolate `HOME` (or `USERPROFILE` on Windows), `CODEX_HOME` and client-specific profile overrides, and set separate `CODEX_GATEWAY_RUNTIME_FILE`, `CODEX_GATEWAY_DAEMON_FILE` and `CODEX_GATEWAY_SERVICE_ID` values. Bind to an unused loopback port and use a local fixture when testing quota, request shape or credentials handling.

From the parent directory of the bundled example, these commands install and exercise the two implemented methods. Replace the path and ID with the new plugin's values when adapting it.

```sh
codex-mixin --no-tui plugin install --source ./hello-mixin --json
codex-mixin --no-tui plugin action --id hello-mixin --action hello --json
codex-mixin --no-tui plugin view --id hello-mixin --slot plugin_detail --json
```

Expect an enabled plugin, `ok: true` for the action, and the configured greeting in the view. The installer copies the source. Reinstall the same ID after changes to update the copy while preserving configuration. For a user-driven install, paste the absolute directory path in Desktop under **Plugins → Install from source**. Local directory installs do not need a market entry.

## Verify the contracts you use

- Plugin UI uses `ui.render` for declared `ui.slots` and `action.run` for declared `ui.actions`; the action ID is `params.payload.action_id`. Keep configurable credentials in `secret` settings, and request `permissions.secrets: own_namespace` only for plugins that consume them.
- Provider plugins use `provider.list_models` for discovery and `provider.prepare_request` for the upstream URL and headers. With the native fast path, Mixin handles HTTP and streaming. Advertise context lengths from provider metadata. Add `provider.fetch_quota` only when the plugin can return account quota.
- Active probes implement `probe.plan` and `probe.analyze`. Test the contract without burning provider credits by routing to a local fixture. Use Mixin's installed CLI and `plugin probe --help` to confirm entry points.

The latest upstream sources include [manifest types](https://github.com/Edward-lyz/codex-mixin/blob/main/src/core/plugin/manifest.rs), [RPC data types](https://github.com/Edward-lyz/codex-mixin/blob/main/src/core/plugin/contract.rs) and [working plugins](https://github.com/Edward-lyz/codex-mixin-plugins/tree/main/plugins). To check a specific version, read the source at the matching release tag or the checkout you are building. If the requested workflow includes publication, validate and package it separately after local install succeeds.
