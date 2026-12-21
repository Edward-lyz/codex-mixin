---
name: mixin-plugin-development
description: Author, migrate, install and test local native Codex Mixin plugins. Use for manifests, Node SDK handlers, reverse host calls, credentials, request hooks, plugin pages, providers, probes, and compatibility across schema 1 and plugin API 1.0/1.1. 开发、迁移和验证本地 Mixin 插件。
---

# Develop a Codex Mixin plugin

Use the [capability map](../../docs/plugin-parity.md) in a source checkout or the [bundled contract](references/stable-api.md) in an app. Check the installed CLI and running gateway independently. A shared API minor does not imply identical callbacks. Verify the desired effect using a local provider before declaring a plugin compatible.

Check the **target host**, not its application version number or a draft RFC: run `codex-mixin --no-tui interface --json`. Use `plugin_platform.plugin_apis`, `stable_api`, `manifest_schemas` and `implemented_capabilities` to choose what the package may rely on; extension capabilities such as `extensions.plan@1` appear in `implemented_capabilities`.

- **New plugin targeting API 1.1:** use manifest `schema_version: 2`, `plugin_api: {"major":1,"min_minor":1,"max_minor":1}`, and the self-contained [SDK example](assets/hello-mixin-sdk/mixin-plugin.json). Copy `mixin-sdk.mjs` beside the entry so release archives remain self-contained. The package's own `version` is independent SemVer.
- **Need API 1.0 hosts too:** widen the range to `min_minor: 0, max_minor: 1` only when every 1.1 feature has a safe fallback. The SDK negotiates 1.0 or 1.1 per process; required 1.1-only capabilities correctly prevent installation on 1.0.
- **API 1.0 without the SDK:** [hello-mixin-stable](assets/hello-mixin-stable/mixin-plugin.json) and its [handler](assets/hello-mixin-stable/index.mjs) show the minimal manual handshake and request dispatch.
- **Maintaining schema 1:** [hello-mixin](assets/hello-mixin/mixin-plugin.json) and its [handler](assets/hello-mixin/index.mjs) remain the experimental no-handshake protocol. Keep a separate artifact when supporting both; changing `schema_version` alone does not migrate the protocol.

Use `declarative` for host-executed rules with no executable entry or handshake. Use trusted `node_stdio` for application code: relative `runtime.entry`, one JSON-RPC 2.0 message per line, and stdout reserved for protocol messages.

## Node plugins

New handlers can use nested camelCase under `serve({ mixin: { ... } })`. For example, register `mixin.gateway.onAttempt` to make a decision before client delivery and return `mixin.gateway.retry()` to request one replay. Declare and approve the grant `gateway.on_attempt@1` separately. Use the host's `plugin_platform.callback_methods` and the SDK's `pluginApi.callbacks` to check exact mappings. The old flat `handlers` form below remains supported. Do not register both forms for one method.

Use the included SDK instead of implementing handshake, concurrent reverse RPC, cancellation, credential redaction and error normalization again:

```js
import { serve } from './mixin-sdk.mjs';

serve({
  capabilities: ['ui.view@1', 'ui.action@1', 'host.log@1'],
  required: ['ui.view@1'],
  actions: ['hello'],
  handlers: {
    'ui.render': async ({ mixin, input }) => ({
      title: 'Hello',
      blocks: input.supported_blocks.includes('text')
        ? [{ type: 'text', body: mixin.option('greeting') }]
        : [],
    }),
    'action.run': async ({ mixin }) => ({
      ok: true,
      message: mixin.option('greeting'),
    }),
  },
});
```

Handlers receive `{ mixin, input }`. `mixin` is a request-scoped facade: never store it globally. Read effective non-secret options with `mixin.option(...)` / `mixin.options()` and keep credentials on the SDK helpers. Declare each reverse capability in `requires` or `optional`, then request its separate grant; listing a capability never grants it.

Read the [API 1.0/1.1 contract reference](references/stable-api.md) before adding any of these:

- `host.log@1` or `host.credentials.status@1`;
- credential rotation with `host.auth.lock@1`, `host.auth.set@1` or `host.auth.remove@1`;
- usage or account helpers such as `mixin.read`, `mixin.load`, `mixin.tag` and `mixin.usage`;
- `gateway.on_request@1`, activation callbacks, or a packaged `ui.page`.

Those features have call-bound permissions and lifecycle rules that the SDK enforces only when the manifest, handshake and handler agree.

## Run the example through the host

From this skill's directory, run in a disposable profile with local Node.js 18+. The sample requires no origin, account or secret.

```sh
(
  sandbox=$(mktemp -d) || exit 1
  export HOME="$sandbox" CODEX_HOME="$sandbox/codex" CODEX_GATEWAY_CONFIG="$sandbox/config.json"
  source_dir="$PWD/assets/hello-mixin-sdk"
  codex-mixin --no-tui plugin validate "$source_dir" --json &&
  codex-mixin --no-tui plugin install "$source_dir" \
    --grant ui.view@1 --grant ui.action@1 --grant host.log@1 --json &&
  codex-mixin --no-tui plugin view hello-mixin-sdk --slot plugin_detail --json &&
  codex-mixin --no-tui plugin action --id hello-mixin-sdk --action hello --json
)
```

Validation checks the manifest without executing the plugin. Install stages and negotiates it. The view should contain a text block; the action should return `ok: true`, `Hello, Mixin!` and `data.logged: true`. In a fresh profile with only `--grant ui.view@1`, viewing still works while the ungranted action is unavailable. `plugin status --json` shows accepted capabilities and `unavailable_optional` reasons.

The installer copies the package; bundle runtime dependencies and keep relative imports inside it. Do not rely on `node_modules`, symlinks or files outside the package. After edits, preview `plugin plan --update ID --json`, then use `plugin update ID` and explicitly approve newly required grants. `plugin logs ID --json` reports bounded host lifecycle events, not plugin stderr.

For gateway, credential or page tests, isolate runtime/daemon files, service ID, XDG/profile overrides and use loopback with synthetic credentials. Check the exact host commit/tag; the [native-plugin integration tests](https://github.com/Edward-lyz/codex-mixin/blob/main/tests/native_plugins/v2.rs) exercise both wire versions. Local testing does not require publishing, changing the market, or installing into the live profile.
