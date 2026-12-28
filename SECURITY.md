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
- Each ten-minute invitation is redeemable once. Full grants can use shared models, read provider quota windows and view aggregate usage across devices. Limited grants expose permitted models and the grant's own retained usage. Per-turn logs and sessions stay on the gateway.
- A successful exchange replaces the invitation digest with a device-key digest and retains its policy. Scoped access keys and device grants use a private store outside portable configuration backups. Their concurrency cap applies per running gateway. Budget reservations are persisted across restarts. Token limits use estimated input and reserve output before dispatch. The final provider count can exceed the estimate. Incomplete reports keep the reservation.
- Use `remote revoke <id>` for invitations and devices or `config keys revoke <id>` for named keys. Use the authenticated `/mixin/v1` surface when sharing access. Regular loopback and LAN endpoints may allow anonymous access independently of a grant. See the [remote access guide](docs/remote-mixin.md).
