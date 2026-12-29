# Runtime image built from the static musl release binaries.
# Build context must contain the extracted binaries as
# dist/docker/{amd64,arm64}/codex-mixin (see the release workflow).
FROM alpine:3.25
ARG TARGETARCH
# Use Alpine's native Node for node_stdio plugins on both image architectures.
# The managed x64 musl binary needs C++ runtime libraries; arm64 has no pinned musl asset.
RUN apk add --no-cache ca-certificates tzdata tini nodejs \
    && adduser -D -h /data codex
COPY dist/docker/${TARGETARCH}/codex-mixin /usr/local/bin/codex-mixin
COPY skills/ /usr/share/codex-mixin/skills/
USER codex
ENV HOME=/data
WORKDIR /data
VOLUME ["/data"]
# 8317: gateway API. 8318: web control panel (its token is printed to the logs).
EXPOSE 8317 8318
# `service start` forks the gateway daemon and the panel stays in the
# foreground, so PID 1 must reap orphans and forward signals itself. tini does
# that, which makes `docker run --init` / compose `init: true` unnecessary.
ENTRYPOINT ["/sbin/tini", "--"]
# Keep the authenticated panel in the foreground during first-time setup.
# The CLI waits for a provider and binds the published port on startup. Only
# actual startup errors reach the retry loop. Double-fork so tini reaps it.
CMD ["sh", "-c", "( (until codex-mixin service start --wait-for-provider --bind 0.0.0.0:8317; do echo 'Gateway startup failed. Retrying in 5s.' >&2; sleep 5; done) & ); exec codex-mixin panel --bind 0.0.0.0:8318"]
