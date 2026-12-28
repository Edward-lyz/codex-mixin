# Security Policy

## Reporting a vulnerability

Report vulnerabilities privately through GitHub Security Advisories:
<https://github.com/Edward-lyz/codex-mixin/security/advisories/new>.
Please do not open a public issue for security problems.

## Supported versions

Only the latest release receives security fixes.

## Security model

- The gateway listens on loopback (`127.0.0.1:8317`) by default.
- When bound to a non-loopback address, the gateway generates an `sk-` access key on first start.
- Requests from loopback and private-LAN peers need no key; public peers receive 401 unless they send the key in `Authorization: Bearer <key>` or `x-api-key`.
- The web panel requires the token generated at each start.
- Provider credentials are stored in the local configuration file.
- For a personal VPS, `serve --remote-only` mounts only the paired-device API under `/mixin/` and a minimal `/healthz`. Keep the panel private. When sharing the regular gateway through a reverse proxy, publish only `/mixin/`. Its routes require authentication even behind a loopback proxy.
- Each ten-minute invitation grants one computer access to shared models, provider quota windows and aggregate usage across devices for currently published models. This includes traffic over time, token counts and cost estimates. Per-turn logs and sessions stay on the gateway. A successful exchange replaces the invitation digest with a device-key digest. The device stores its own credential. Use `remote devices` and `remote revoke <id>` on the issuing server to revoke future requests, including access to cached quotas and aggregate usage. See the [remote access guide](docs/remote-mixin.md).
