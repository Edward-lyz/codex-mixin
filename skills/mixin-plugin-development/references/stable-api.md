# Plugin API 1.0 and 1.1: authoring contracts

## Check the actual host

Run `codex-mixin --no-tui interface --json`. A 1.1 host may implement only some of the newer optional capabilities. Compare `plugin_platform.implemented_capabilities`, `callback_methods` (wire method to grant), and `host_methods` with `pluginApi.callbacks` and `pluginApi.host` exported by the SDK. When the host lacks discovery fields, check its implementation explicitly. Admission, handler registration and working end-to-end behavior are separate checks.

The SDK accepts nested camelCase callbacks. Declare the corresponding grants in the manifest and approve them at install. Existing flat `handlers` are compatible, with duplicate definitions rejected.

```js
import { serve } from './mixin-sdk.mjs';

serve({ mixin: { gateway: {
  onAttempt({mixin, input}) {
    if (input.provider_id === 'demo' && input.model_id === 'test' &&
        input.reported_model?.endsWith('-blocked')) return mixin.gateway.retry();
    return mixin.gateway.accept();
  },
} } });
```

The example needs `gateway.on_attempt@1`. The gateway withholds a bounded prefix and inspects the first reported identity, or passes null when the first output arrives without one. A request can replay once per target. A second retry verdict fails that target. Already delivered text cannot be retracted. Use a loopback fixture, and assert both the upstream call count and the absence of discarded output.

| Purpose | Author entry | Scope |
| --- | --- | --- |
| Request lifecycle | `mixin.gateway.onBegin`, `onFinish`, `onSignIn`, `onUsage` | The round ID correlates begin, routing and finish. Usage and sign-in are separate projections with no request body. |
| Per-target routing | `onRoute`, `onAccount`, `onProvider`, `onHeaders` | Return a permutation of configured candidates, choose an approved seat, rewrite conversational fields, or add restricted metadata. Never pick an arbitrary origin. |
| Output | `onEvent`, `onResponse` | Require explicit read and mutate permissions. Deltas and terminal snapshots are separate events. Terminal drops produce a failure. |
| Provider | `mixin.provider.fetch`, `listModels`, `fetchQuota` | Custom transport requires `fast_path_http:false`, body permissions and a fetch grant. Return a native Response. Pass the handler signal to network requests. Keep `prepareRequest` for host-owned HTTP. |
| Accounts | `mixin.auth.checkin`, `calls`, `actions`, `action`, `prompt`, `validate`, `authorize`, `callback`, `cancelAuthorization`, `import` | Grant only the relevant slots. Background check-in needs the gateway, `auto_checkin` and a dedicated credential grant. Use opaque account references. |
| Tools | `mixin.tool.list`, `call`, `mixin.search.list`, `query`, `read` | MCP stdio and explicitly enabled HTTP. Check the route, permission, deadline and cancellation behavior independently. |
| UI and agents | `mixin.tui.showToast`, `mixin.page.service`, `mixin.agent.connect`, `mixin.agent.own` | Toast is a reverse method. Page services are allowlisted. Agent patches and vendor model lists are distinct callbacks. |

All new handlers receive a request-scoped facade. API 1.1 handlers get a cancellation signal. Check `plugin status --json` for what was actually accepted. Use the shipped SDK copy only from the same revision as the rest of the package.

These are wire contracts for manifest **schema 2**, independent of host release numbers. Check the target binary with `codex-mixin --no-tui interface --json`; use the source at that exact commit/tag when a field is ambiguous. Prefer the copy bundled with the [SDK example](../assets/hello-mixin-sdk/mixin-sdk.mjs).

### Gateway callback permissions

Use `mixin.gateway.onBegin` before candidate selection and `mixin.gateway.onProvider` for one candidate. Return `{body, state}` to replace the canonical Responses body and update the private JSON state. Subsequent callbacks can update the same state up to 64 KiB per request and installation. Client protocol, original stream flag, client label and opaque main, child and parent session references are preserved across fallback. The lifecycle callbacks receive the original client context, including its source classification and bounded query and working-directory hints.

The original `onRequest` handler can only change conversation fields. These additional grants modify the new callbacks and do not create more RPC methods.

- `gateway.model_map@1` allows `onBegin` to replace `body.model` with an enabled catalogue model on the same provider. The gateway keeps the client alias and validates the mapped target before sending.
- `gateway.request_options@1` allows `onBegin` or `onProvider` to adjust sampling, reasoning, service tier, output limit, parallel tool use and insert missing empty required arrays into object tool schemas. It cannot change the stream mode, credentials or tool identity.

The market SDK includes `magpie-gateway.mjs` for reviewed JavaScript modules. Use `serve(magpieGateway(module))` for middleware or pass `{kind:"hooks"}` to the adapter for asynchronous hooks. New grants still need explicit approval.

## Negotiate the version and capabilities

Declare `plugin_api: {"major":1,"min_minor":1,"max_minor":1}` for a new API 1.1 plugin. Use `min_minor: 0` only when the same implementation works on API 1.0 and every 1.1 feature has a fallback. The host chooses the highest minor in the intersection.

Put capabilities in `requires` only when the plugin cannot work without them; put fallback features in `optional`. Neither list grants permission. Each required capability must be implemented by the host, compatible with the runtime and registration, and explicitly approved at install/update time.

For Node plugins, the first message during staged install and on every new process is:

```text
plugin.handshake
params: {api, offered, grants, limits, host_methods?}
result: {api, accepted, implemented_methods?, implemented_actions?}
```

Return the selected `api` and a subset of `offered`. API 1.1 adds `host_methods` and requires `implemented_methods`; `implemented_actions` lists dynamic RPC action IDs only, not host bindings or declarative actions. Missing an entry needed by an accepted capability fails with `missing_implementation`. Do not read settings or credentials during handshake. Do not downgrade silently after a failed handshake.

After handshake, business calls use `params: {call_id, input, settings, credentials?}` rather than the schema-1 `payload`/whole-secrets envelope. API 1.1 may also provide scoped `provider_id`, `auth_key` and `account_ref`. A handler returns a JSON-RPC `result`, or an `error` whose `data` may contain host-recognized `code`, `retryable`, `committed` and `stage`. Never put credentials in errors or logs.

Use the SDK's `serve({capabilities, required, handlers, actions?, activate?, ...})` rather than implementing this state machine again. `createPlugin(options)` is available when embedding dispatch.

## Core capabilities

| Capability | Contract |
|---|---|
| `ui.view@1` / `ui.action@1` | Declare `ui.slots` / `ui.actions`. `ui.render` receives `input.slot` and `input.supported_blocks` and returns `{title, blocks}` using offered block types. `action.run` receives `input.action_id`, user arguments in `input.input`, and `input.operation_id`; return `{ok, message, data?}`. Host supplies plugin/action IDs. A declared `input_schema` must be a closed object of string/integer/number/boolean properties. |
| `provider.http@1` | `provider.list_models({provider_id})` returns `{models:[{id,...}]}`; `provider.fetch_quota({provider_id})` returns `{windows:[...]}`. `provider.prepare_request({provider_id,model_id,default_url,reason})` returns `{url?,headers?,body_patch?,cache_ttl_secs?}`; `reason` is `request` or `auth_rejected`. Mixin owns HTTP, streaming and retry. |
| `provider.wire_policy@1` | With authorization, a model may return `wire:{protocol,api_path}`. The path stays relative and cannot override credentials, protected headers or the outbound origin. |
| `provider.selected_credential@1` | When a provider supports both static and browser credentials, `prepare_request` may return `uses_refresh_credential`. The host still decides expiry, 401 refresh and CAS behavior. |
| `declarative.rules@1` | Use `runtime.kind: "declarative"` for host-executed rules. Bind typed settings through `declarative.setting_bindings`. Request rewriting/redaction and stream filtering use the host pipeline; forced policies return an error instead of sending an unsafe upstream request. |
| `observer.health@1` / `probe.active@1` | Node observers implement `observer.on_turn_finished`, receive `{event_id,target,outcome,timings,usage}`, and return `{health_suggestion?:{status,confidence,ttl_secs,signals}}`. Probes implement `probe.plan({target,budget})` returning `{challenges}`, and `probe.analyze({target,observations,scoped_health})` returning `{summary,health_suggestion?}`. Host binds source, target and clock. Use synthetic loopback fixtures, not paid provider credits. |
| `agent.patches@1` | `agent.render_patches` returns constrained `{files,launch_env,default_model?}`. Refer to the managed key as the literal `{{api_key}}`. The host validates declared files, fields, variables and placeholders before materializing them. |

Read the [composable extensions guide](../../../docs/plugin-extensions.md) when a package also uses `extensions.plan@1`, content digests, scoped grants, `transform@1`, `subscription@1` or `metrics.own@1`. Check the target host for that extension before using it.

Provider plugins must declare `capabilities.provider`, including `provider_id`, `display_name`, `base_url`, `protocol` and the provider's supported behavior. Without that object the host does not enable provider RPCs. When `supports_quota` is true, implement `provider.fetch_quota`.

## API 1.1: request-scoped host calls

Handlers receive `{mixin, input}`. `mixin` belongs to one active call or activation; never save it globally. The common facade is:

| Helper | Use |
|---|---|
| `mixin.option(key)` / `mixin.option(provider,key)` / `mixin.options()` | Snapshot effective non-secret options. A provider-scoped call is bound to `provider_id` and rejects another provider with `permission_denied`. |
| `mixin.config.get()` | Read-only non-secret snapshot of this package's settings plus defaults. It cannot read global configuration. |
| `mixin.account(providerId)` | Return the opaque per-install slot reference supplied with the call. It is not a user ID and does not survive reinstall. It is unavailable when the host cannot determine a unique credential, including custom selection in `provider.prepare_request`. |
| `mixin.credentials.get/has/values` | Read only credentials already authorized for this handler. |
| `mixin.credentials.status(slot)` | Requires `host.credentials.status@1` and the handler's existing credential grant for that declared secret. Returns `{configured,expires_at_ms?}`; it is not a separate metadata-only grant. |
| `mixin.auth.get()` | Return a frozen JSON session only when the host selected one unique non-empty credential for this call. No binding returns `undefined`; a bound non-object is `invalid_input`. |
| `mixin.app.log(level,message)` | Requires `host.log@1`. Levels are `info`, `warn`, `error`. The host records the parent method and maps message onto a diagnostic-code whitelist; arbitrary text becomes `plugin_log`. |
| `mixin.read("usage:summary",{period})` | Requires `host.read.usage_summary@1` and, for Node handlers, is available only in `ui.render`. Periods are UTC `today`, `7d`, `30d`. |

The usage summary contains `since`, `calls`, `errors`, `input`, `output`, `cacheRead`, `cost`, `unpricedRequests`, `models`, `totalModels` and `truncated`. `cost` is the priced portion or `null` when nothing was priced; render `null` as unpriced, not zero. Model totals aggregate by name and omit provider, session and account details. Corrupt storage returns `unavailable`.

If implementing the wire directly, a plugin reverse request uses a string ID beginning with `p:` and exactly one identity: `call_id` for a business call or `activation_id` for background reporting. Keep reading both directions while a handler is running; waiting for the handler before reading host replies deadlocks reverse calls. Only negotiated, granted, accepted capabilities are callable. Permissions end with the call and cannot be borrowed by handshake, migration or later work. Handle `missing_capability`, `permission_denied`, `call_expired`, `rate_limited`, `conflict`, `invalid_input` and `unavailable` by code, not message text.

## Credentials and account rotation

Declare HTTPS provider origins in `permissions.upstream_origins` and approve each with `--grant-origin ORIGIN`. Browser login uses separate HTTPS `auth_origins` / `--grant-auth-origin`.

A secret needs a `settings_schema` field of kind `secret`, `permissions.secrets: "own_namespace"`, and an explicit `permissions.credentials` mapping such as `{"provider.prepare_request":["api_key"]}`. Approve that scope with `--grant-credential provider.prepare_request:api_key`; for an unbound action use `action.run/<action_id>`. Configure secrets with `plugin config set --secrets-json` and prefer the CLI's `@env:VAR` indirection. Never infer a grant from a capability or expose a secret through views, actions, pages, reports or errors.

Login, refresh and model sync are explicit action bindings, not effects inferred from an action ID. Declare `auth.browser@1` or `auth.refresh@1` when the corresponding binding is used, and explicitly approve the purpose with `--grant-credential auth.complete:<purpose>` or `--grant-credential auth.refresh:<purpose>`:

```json
{"kind":"auth_browser","purpose":"account","post_sync_models":true}
{"kind":"auth_refresh","purpose":"account"}
{"kind":"sync_models"}
```

`auth.begin` receives the host credential revision and returns `{authorization_url,state,expires_at_ms}` within the approved origin. `auth.complete` receives state, purpose and that original revision, not the current secret. `auth.refresh` receives only its approved target. A write returns `{credential_update:{key,value,expected_revision,expires_at_ms?}}`, where `value` is a non-empty string no larger than 128 KiB; the host checks the original transaction and stores it. A later model-sync failure does not undo a committed login: inspect `committed:true, stage:"sync_pending"` and do not start another login.

For read/modify/write rotation, use `host.auth.lock@1` with the bound session:

```js
await mixin.auth.lock({ path: { id: providerId } }, async stored => {
  const next = await exchangeOrReuse(stored);
  await mixin.auth.set({ path: { id: providerId }, body: next });
  return next;
});
```

The SDK serializes the callback and always releases the lease. `lock` also needs `host.auth.lock` and `host.auth.unlock` in `host_methods`; `set` needs `host.auth.set@1`, and `remove` needs `host.auth.remove@1`. Calling `set` or `remove` outside a lock still acquires and releases a lock, so it also needs `host.auth.lock@1` plus both host methods. The host allows lock/set only in `provider.list_models`, `provider.fetch_quota` or an explicitly confirmed `dangerous: true` action; removal is only for a confirmed dangerous action. The current handler must be granted exactly one credential key, and it must be the selected session. A competing lock returns retryable `conflict`. Detached work left after the callback ends gets `call_expired`; it cannot borrow the lease.

All API 1.1 `dangerous` actions require explicit `--confirm`. Declare `ui.action@1` and the action-specific credential scope before relying on a dangerous action.

## Activation reporting

For a provider Node plugin, register `activate({mixin,signal})` in `serve`. The gateway sends `plugin.activated` with `{activation_id,provider_id,settings,load_ttl_ms}` after activation. Installation probes and one-shot CLI calls do not start it. Stop background work when `signal` aborts. The activation facade is frozen and exposes only options/configuration plus:

| Call | Capability | Semantics |
|---|---|---|
| `mixin.load(provider,{model:number|null})` | `host.models.load@1` | Non-negative finite load; entries expire after `load_ttl_ms` (default 300000); `null` clears. |
| `mixin.tag(provider,{model:string|null})` | `host.models.tag@1` | Tags are at most 64 bytes; `null` clears. |
| `mixin.usage(provider,{eventId,model,kind,input?,output?,cacheRead?,cacheWrite?,ms?,status?})` | `host.usage.report@1` | Retrying the same event ID and payload returns `{duplicate:true}`; different content with the same ID is `conflict`. |

Use the manifest provider ID and a synced, selected model. Generate one stable `eventId` per event and reuse it only for that retry. The host keeps up to 512 distinct IDs per installation and grant revision across process restarts, then returns `rate_limited` instead of evicting and risking duplicate billing. `plugin status --json` lists these under `plugin_reports`, separate from gateway-measured usage. Disabling or uninstalling clears reports.

## Gateway request hooks

A Node middleware declares `gateway.on_request@1`, `capabilities.hooks: ["before_request"]`, `permissions.read_body: true` and `permissions.mutate_body: true`:

```js
serve({
  capabilities: ['gateway.on_request@1'],
  handlers: {
    'gateway.on_request': async ({ input }) => {
      if (input.provider_id === 'blocked') return { deny: true };
      if (!Array.isArray(input.body?.messages)) return {};
      return { body: { ...input.body, messages: rewrite(input.body.messages) } };
    },
  },
});
```

Input is `{body,provider_id,model_id}` with credential material removed. Return `{}` to pass, `{deny:true}` to reject, or `{body:replacement}` as a complete replacement. Only top-level `input`, `instructions`, `messages` and `system` may change: `input` is a string or array, `instructions` a string, `messages` an array, and `system` a string or array; `null` is also accepted for each. Original and replacement bodies are limited to 3 MiB. Calls have a 10-second timeout and run in plugin-ID order. API 1.0 never enables the capability; requiring it fails negotiation there.

## Packaged pages

Declare `ui.page@1` in `requires` and describe the page:

```json
{
  "requires": ["ui.page@1", "host.read.usage_summary@1"],
  "optional": ["ui.page.options@1"],
  "ui": {
    "page": {
      "title": "Usage",
      "html": "page/index.html",
      "styles": ["page/style.css"],
      "scripts": ["page/app.js"]
    }
  }
}
```

Paths are package-relative. HTML, CSS and JS are UTF-8 and limited to 256 KiB total. The host renders the page in an isolated sandboxed iframe, sanitizes HTML and loads styles/scripts in declaration order. The page script waits for initialization and uses only the bridge:

```js
await window.mixin.ready;
const {period = 'today'} = await window.mixin.options.get();
const summary = await window.mixin.read('usage:summary', {period});
if (period !== '7d') await window.mixin.options.set({period: '7d'});
```

`options.get()` returns this package's non-secret options. `options.set(values)` needs `ui.page.options@1`; use `null` to restore a default. Provider pages cannot change settings through the page because provider settings must go through host configuration and authorization refresh. `read()` needs `host.read.usage_summary@1`. `copy(text)` needs a recent user gesture and host confirmation. Clean up `onTheme`, `onVisibility` and `onAction` listeners returned by the bridge when the page unmounts.

For headless checks after enabling the plugin, use `plugin page ID --json` to get resources and the current `revision`, then:

```sh
codex-mixin --no-tui plugin page-read ID --name usage:summary --period 7d --revision REV --json
codex-mixin --no-tui plugin page-options ID --revision REV --values-json '{"period":"7d"}' --json
```

Replace `ID` and `REV` with observed values. `stale_revision` means reopen the page and use its current authorization. The bridge and page assets are only for the host panel; they do not turn a plugin into an operating-system sandbox.

## Validation and diagnostics

Run `plugin validate SOURCE --json` to check the manifest without executing it, `plugin plan SOURCE --json` to inspect required grants and extension scopes, and `plugin install SOURCE --grant CAP@1 ...` with only the permissions the package needs. Use `plugin status --json` for accepted capabilities, unavailable optionals, grant revisions and report state, and `plugin logs ID --json` for bounded host lifecycle events.

For updates, preview `plugin plan --update ID --json`, then run `plugin update ID` and explicitly approve any added grants. Do not auto-approve generated extension scopes. A negotiated package does not silently fall back to schema 1.
