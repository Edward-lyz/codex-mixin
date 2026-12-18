# Vendored `gpui-fast-windows`

This directory holds the published `gpui-fast-windows` 0.1.23 crate with the
upstream Windows frame-scheduling fix applied:

- Source: `gpui-fast-windows-0.1.23` from crates.io
- Patch: <https://github.com/longbridge/gpui-fast/pull/268>
  ("windows: Avoid lost VSync wakeup when a window is not presentable"),
  merged as `6b5c9c0518f538cc9694e17607761141287e37fb`

`gpui-kit` 1.0.0 pins `gpui-fast` 0.1.23, whose VSync worker skips a window that
is hidden, minimized or cloaked before clearing its pending frame request. The
stale pending bit then swallows later `notify`/`refresh` requests, leaving the
window unresponsive to clicks until another event wakes the worker.

Remove `[patch.crates-io]` from `desktop/Cargo.toml` and this directory once
`gpui-kit` resolves a `gpui-fast` release that includes that fix.
