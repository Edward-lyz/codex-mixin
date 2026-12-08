# Gateway and client integration

## Gateway unavailable

- Compare the config path from `interface --json` with the failing instance. Check the configured bind, running version and health URL in `service status --json` when returned. Inspect `service logs --lines 100` for the first startup error, such as invalid config, a bind conflict, or a required credential. Check the owner of an occupied port before changing the bind or stopping a process.
- `GET /healthz` on the actual gateway address checks listener reachability and reports readiness. It does not send model traffic or prove upstream credentials work. If the gateway is reachable locally but the client runs elsewhere, verify the address and port from the client's host. A container or another machine has its own loopback interface.
- For a gateway-only reproduction with temporary data, run `codex-mixin --no-tui serve --no-client-sync --bind 127.0.0.1:PORT`. This foreground mode skips client sync and service management. Query its actual listener directly, since commands that require gateway runtime metadata may report the service as stopped.
- For failures at login or after upgrades, use `codex-mixin --no-tui service autostart status --json` to inspect the managed startup separately from the running daemon. Compare the configured executable and the process actually listening.
- `doctor --quick --json` collects diagnosis. `doctor --fix` can change permissions, clean up stale runtime state, and start the gateway. Pick the repair that matches the evidence and the requested scope.

## One agent cannot connect or see models

```sh
codex-mixin --no-tui agent list --json
codex-mixin --no-tui provider list --json
```

- Look up the agent's installation, integration state, and config. `pending` can mean a native import or runtime confirmation is outstanding. An installed client can be unconnected or using a different profile, shell, or startup environment. For agents that need managed launch, compare the environment of the ordinary launch with `agent run AGENT_ID`. Some agents use vendor-native model management instead of the Mixin gateway.
- Match the client's configured base URL and API protocol with the running gateway. Use `GET /v1/models` with the same gateway credential and network path as that client. Keep the credential in its existing private source and redact it from commands or output shared with others. A working catalog with a stale client picker points to client model selection or sync. Check that the agent loaded its managed profile before reapplying config or reconnecting it.
- Treat a Web panel login token, a gateway client key, and an upstream provider credential as separate credentials. Locate a `401` or `403` by the endpoint and whether the request reached the upstream. For panel-only failures, check the panel's own listening address and current session token. For failures after a provider request, follow [requests and models](requests-and-models.md).
