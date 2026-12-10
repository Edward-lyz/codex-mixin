---
name: mixin-plugin-development
description: Author, migrate, install and test local native Codex Mixin plugins. Use for manifests, Node stdio handlers, providers, probes, declarative rules, and compatibility between the experimental schema 1 and stable plugin API 1.0. 开发、迁移和验证本地 Mixin 插件。
---

# Develop a Codex Mixin plugin

Check the **target host**, not its application version number or a draft RFC: run `codex-mixin --no-tui interface --json`. Look for `plugin_platform.stable_api`, `manifest_schemas` and `implemented_capabilities`.

- **New plugin on a supporting host:** use manifest `schema_version: 2` and `plugin_api: {"major":1,"min_minor":0,"max_minor":0}` for the first stable plugin API, **1.0**. The package's own `version` is an independent SemVer. Start from the [stable manifest](assets/hello-mixin-stable/mixin-plugin.json) and [Node handler](assets/hello-mixin-stable/index.mjs).
- **Maintaining an older integration:** [hello-mixin](assets/hello-mixin/mixin-plugin.json) and its [handler](assets/hello-mixin/index.mjs) are the unchanged **experimental schema 1** example: no handshake; calls use `params.payload`, `params.settings` and the legacy `params.secrets` envelope. An old host cannot load schema 2. Keep a separate compatible artifact if supporting both; do not just change the schema number.

Choose `declarative` for host-executed rules: no executable entry or RPC handshake. Choose trusted `node_stdio` for application code: relative `runtime.entry`, one JSON-RPC 2.0 request/response per line, matching `id`; stdout is protocol only. Stable Node receives `plugin.handshake` first during staged install **and on each new process**. Negotiate without side effects, accept only implemented offered capabilities, and use `params.input` for subsequent calls. See the [contract reference](references/stable-api.md) for grants, wire shapes, auth, and unsupported features.

## Run the example through the host

From this skill's directory, run in a disposable profile with a local Node.js 18+ available. The sample requires no origin, account or secret.

```sh
(
  sandbox=$(mktemp -d) || exit 1
  export HOME="$sandbox" CODEX_HOME="$sandbox/codex" CODEX_GATEWAY_CONFIG="$sandbox/config.json"
  source_dir="$PWD/assets/hello-mixin-stable"
  codex-mixin --no-tui plugin validate "$source_dir" --json &&
  codex-mixin --no-tui plugin install "$source_dir" --grant ui.view@1 --grant ui.action@1 --json &&
  codex-mixin --no-tui plugin view hello-mixin-stable --slot plugin_detail --json &&
  codex-mixin --no-tui plugin action --id hello-mixin-stable --action hello --json
)
```

Validation checks the manifest without executing the plugin. Install stages and negotiates it. The view should contain a text block and the action should return `ok: true` and `Hello, Mixin!`. Repeat in a fresh profile with only `--grant ui.view@1`: viewing still works, running the ungranted action does not. Use `plugin status --json` to inspect each installation's accepted capabilities and `unavailable_optional` reasons.

The installer copies the package; bundle runtime dependencies (not `node_modules` or symlinks). After editing, run `plugin update ID --json` to reread its recorded source with its previous grants; review changed permissions explicitly rather than silently broadening them. `plugin logs ID --json` shows bounded host lifecycle events, not plugin stderr. A negotiated installation does not silently downgrade to schema 1. Local testing does not require publishing, changing the market, or installing into the user's live profile.

For gateway or client tests, also isolate runtime/daemon files, service ID, XDG/profile overrides and use loopback with synthetic credentials. Check the source at the host's exact commit/tag for version-specific behavior; [the host's native-plugin integration tests](https://github.com/Edward-lyz/codex-mixin/blob/main/tests/native_plugins/v2.rs) exercise both wire formats.
