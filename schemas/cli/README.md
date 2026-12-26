# CLI JSON output schemas

JSON Schema (draft 2020-12) for the stdout of `codex-mixin <command> --json`. Native shells and scripts can validate against these files. Objects may gain fields in later versions; consumers should ignore unknown fields. `codex-mixin interface --json` reports `protocol_version`, which changes only on breaking changes.

| Command | Schema |
|---|---|
| `codex-mixin agent list --json` | [agent-list.schema.json](agent-list.schema.json) |
| `codex-mixin agent versions --json` | [agent-versions.schema.json](agent-versions.schema.json) |
| `codex-mixin codex-status --json` | [codex-status.schema.json](codex-status.schema.json) |
| `codex-mixin config keys list --json` | [config-keys-list.schema.json](config-keys-list.schema.json) |
| `codex-mixin config --scope effective --json` | [config.schema.json](config.schema.json) |
| `codex-mixin context config get --json` | [context-config-get.schema.json](context-config-get.schema.json) |
| `codex-mixin context stats --json` | [context-stats.schema.json](context-stats.schema.json) |
| `codex-mixin doctor --quick --json` | [doctor.schema.json](doctor.schema.json) |
| `codex-mixin ech status --json` | [ech-status.schema.json](ech-status.schema.json) |
| `codex-mixin fusion models --json` | [fusion-models.schema.json](fusion-models.schema.json) |
| `codex-mixin interface --json` | [interface.schema.json](interface.schema.json) |
| `codex-mixin providers list --json` | [providers-list.schema.json](providers-list.schema.json) |
| `codex-mixin quota --json` | [quota.schema.json](quota.schema.json) |
| `codex-mixin route list --json` | [route-list.schema.json](route-list.schema.json) |
| `codex-mixin route models --json` | [route-models.schema.json](route-models.schema.json) |
| `codex-mixin status --json` | [status.schema.json](status.schema.json) |
| `codex-mixin usage --json` | [usage.schema.json](usage.schema.json) |

`providers list --json` still publishes exactly one `id: "official"` / `kind: "official"` / `preset_id: null` row for the default ChatGPT account, which is now an ordinary provider instance. That row additionally reports the real instance behind it (`instance_id`, `preset`, `model_selection`, `oauth_binding_source`, `binding_state`) and the actions the backend supports for it (`available_actions`, also present on configured rows). `interface --json` describes the same instance under `default_account` and advertises the feature through `capabilities.default_account_projection` and `capabilities.provider_available_actions`; consumers that do not read these fields keep the previous view.

`usage --turns --json` returns the gateway's row array. Adding `--include-local` or `--agent` uses the on-disk ledger and returns an object with `turns` (the same row fields plus `source`: `gateway` or `local_session`; local rows also have an opaque `local_call_id`) and `unreadable_agents` (a list of Agent labels whose native logs were only partially readable). `interface --json` lists the supported native sources under `local_usage_agents`. Agent labels are matched literally, ignoring ASCII case; an unmatched label returns an empty list.

### Cache hit rates

`usage --json`, `usage --days N --json` and `usage --daily --json` report the cache sample separately from the full token totals. For a group of rows, sum `observed_cache_read_tokens` as hits and `observed_uncached_input_tokens` as misses. Misses already include cache writes. The percentage is `100 * hits / (hits + misses)`. When the denominator is zero the rate is unknown. A measured miss contributes a positive denominator even if hits are zero.

Older gateways omit both counters. A single row can still display its `cache_hit_percent`. Without sample weights a combined rate cannot be recovered from the raw token totals, which include prompts without cache measurements.

The counters reflect what the gateway recorded. Before [the cache accounting fix](https://github.com/Edward-lyz/codex-mixin/pull/276), a gateway could persist partial samples or count missing cache reports as misses. Upgrading preserves those totals. There is no per-row marker that can separate old contributions from new ones, including on the upgrade day. Treat rates spanning that history as estimates. For a measured rate, choose UTC days that started after upgrading the gateway. If a view requires an exact rate and cannot establish that boundary, show it as unknown.
