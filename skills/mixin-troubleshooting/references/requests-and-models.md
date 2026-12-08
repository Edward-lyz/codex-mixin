# Requests, models and providers

## Find the model and route that ran

```sh
codex-mixin --no-tui provider list --json
codex-mixin --no-tui route list --json
codex-mixin --no-tui route get --model MODEL_ID --json
codex-mixin --no-tui usage --turns --limit 20 --json
```

- Compare the client's exact model ID against the live gateway model list, configured selected models, and route entry. Provider slugs, upstream IDs, `official:<slug>` references and virtual `auto/<id>` entries have different roles. If saved changes are missing from the running gateway or the client's catalog, check when that instance loaded its config. `config apply` applies saved changes to the gateway and connected client catalogs, so use it when applying those changes is intended.
- For failover, inspect the `model failover` log, recorded upstream turn and the point at which output started. The response's visible model can remain the requested ID after a fallback. A failure after streaming output has started is different from a failure before the first output. For a scheduled route, check the active time slot in the gateway's local time. For fusion, separate failures in panel, judge and final-model calls.
- For missing or incorrect context lengths, compare the configured or discovered model metadata with the selected upstream model, then inspect the model catalog actually loaded by the client. Check context-engine state with `codex-mixin --no-tui context status --json` if the symptom involves compaction or archived turns.

## Diagnose an upstream or streaming failure

- Use the gateway log's timestamp or request ID to match the request to the actual provider, endpoint, upstream status and error. An upstream `401`/`403` points to that provider's auth or account access. For `429`, use the upstream message and account quota to distinguish rate limiting from exhausted credits. Connection and TLS failures call for checking DNS, proxy, certificates and endpoint reachability from the gateway process.
- `codex-mixin --no-tui provider test PROVIDER_ID --json` reports the scope of the check. `configuration` validates a static model source locally. `models_endpoint` checks model discovery through the upstream endpoint. Neither runs inference. Use `codex-mixin --no-tui quota --provider PROVIDER_ID --json` for supported quota sources. A provider can support inference without reporting quota.
- Reproduce the affected protocol with a short, non-sensitive prompt. Compare non-streaming with the client's actual SSE or WebSocket transport where supported. An HTTP `200` can carry a stream error or failure event. Check the first event, terminal event, finish reason, tool-call IDs and argument fragments that the failing feature uses. Compare a direct provider model with the virtual route or middleware path, and use a local fixture when validating protocol conversion. Keep real user message content out of shared traces.
- For usage discrepancies, compare the same time window, provider and model in turn history. `usage --turns` uses the running gateway recorded in runtime metadata. For a bare foreground server started with `serve --no-client-sync`, query `GET /v1/usage/turns` on its actual listener. Keep gateway-observed token usage, dashboard estimates and provider-reported allowances separate.
