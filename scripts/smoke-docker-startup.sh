#!/usr/bin/env bash
# Exercise the image's default command with published ports and a disposable
# /data volume. Only the synthetic upstream runs on the Linux Docker host.
set -Eeuo pipefail
trap 'echo "Docker smoke failed at line $LINENO" >&2' ERR

image="${1:?usage: smoke-docker-startup.sh <image>}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
scratch="$(mktemp -d)"
container="" proxy="" volume="" upstream_pid=""
cleanup() {
  if [[ -n "$proxy" ]]; then docker rm -f "$proxy" >/dev/null || true; fi
  if [[ -n "$container" ]]; then docker rm -f "$container" >/dev/null || true; fi
  if [[ -n "$volume" ]]; then docker volume rm "$volume" >/dev/null || true; fi
  if [[ -n "$upstream_pid" ]]; then
    kill "$upstream_pid" 2>/dev/null || true
    wait "$upstream_pid" 2>/dev/null || true
  fi
  rm -rf -- "$scratch"
}
trap cleanup EXIT

# Bind only to the bridge so the container can reach the existing E2E fixture.
bridge="$(docker network inspect bridge -f '{{(index .IPAM.Config 0).Gateway}}')"
node "$root/scripts/e2e_mock_provider.mjs" openai synthetic-key \
  "$scratch/requests" "$scratch/port" 0 "$bridge" &
upstream_pid=$!
for _ in {1..100}; do
  [[ -s "$scratch/port" ]] && break
  sleep 0.1
done
upstream="http://$bridge:$(<"$scratch/port")"
echo '{}' >"$scratch/metadata.json"
volume="$(docker volume create)"
container="$(docker run -d -p 127.0.0.1::8317 -p 127.0.0.1::8318 \
  -v "$volume:/data" -v "$scratch/metadata.json:/metadata.json:ro" \
  -e CODEX_GATEWAY_MODEL_METADATA=/metadata.json \
  -e CODEX_MIXIN_NODE_DIST_URL=http://127.0.0.1:1 "$image")"

# Never print container logs or put the per-start token in curl's arguments.
panel_request() {
  curl -sS --max-time 30 -H @- "$panel/$1" "${@:2}" <<<"Authorization: Bearer $token"
}

wait_for_panel() {
  panel="http://$(docker port "$container" 8318/tcp)"
  gateway="http://$(docker port "$container" 8317/tcp)"
  curl -fs --retry 20 --retry-all-errors --retry-delay 1 --max-time 2 "$panel/" >/dev/null
  token="$(docker logs "$container" 2>&1 | sed -n 's/.*&token=\([a-f0-9]*\)$/\1/p' | tail -1)"
  [[ -n "$token" ]]
  [[ "$(curl -sS --max-time 5 -o /dev/null -w '%{http_code}' "$panel/api/snapshot")" == 401 ]]
}

check_gateway() {
  curl -fs --retry 30 --retry-all-errors --retry-delay 1 --max-time 2 "$gateway/healthz" |
    jq -e '.ok == true' >/dev/null
  panel_request api/snapshot |
    jq -e '.status.gateway == "running" and .status.bind == "0.0.0.0:8317" and .providers[0].id == "first"' >/dev/null
  curl -fsS --max-time 20 "$gateway/v1/models" | jq -e 'any(.data[]; .id == "shared-first")' >/dev/null
  curl -fsS --max-time 20 "$gateway/v1/responses" \
    --json '{"model":"shared-first","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"ping"}]}],"stream":true}' >"$scratch/response"
  grep -q 'response.completed' "$scratch/response"
  grep -q 'beta' "$scratch/response"
}

echo "Checking authenticated setup on a fresh volume"
wait_for_panel
# A reverse proxy must be able to expose setup before the API port is ready.
address="$(docker inspect -f '{{.NetworkSettings.Networks.bridge.IPAddress}}' "$container")"
# Serve the repository's credential-free example as a local plugin bundle.
tar -czf "$scratch/plugin.tgz" -C "$root/skills/mixin-plugin-development/assets/hello-mixin-stable" \
  mixin-plugin.json index.mjs
chmod 644 "$scratch/plugin.tgz"
cat >"$scratch/panel.conf" <<EOF
server {
  listen 80;
  location = /plugin.tgz { root /usr/share/nginx/html; }
  location / { proxy_pass http://$address:8318; }
}
EOF
proxy="$(docker run -d -p 127.0.0.1::80 \
  -v "$scratch/panel.conf:/etc/nginx/conf.d/default.conf:ro" \
  -v "$scratch/plugin.tgz:/usr/share/nginx/html/plugin.tgz:ro" nginx:stable-alpine)"
panel="http://$(docker port "$proxy" 80/tcp)"
curl -fs --retry 20 --retry-all-errors --retry-delay 1 --max-time 2 "$panel/" >/dev/null
[[ "$(curl -sS --max-time 5 -o /dev/null -w '%{http_code}' "$panel/api/actions/stream" --json '{}')" == 401 ]]
config_path="$(panel_request api/snapshot | jq -er '
  select(.status.configured == false and .providers == [] and any(.provider_catalog.presets[]; .id == "custom"))
  | .status.config_path')"
if curl -fs --max-time 2 "$gateway/healthz" >/dev/null; then
  echo "Gateway reported ready without a provider" >&2
  exit 1
fi
# Cross two of the old five-second retries before committing the first provider.
sleep 11
setup_log="$(docker logs "$container" 2>&1)"
errors="$(grep -cE 'provider configuration is (missing|empty)|gateway not started yet' <<<"$setup_log" || true)"
echo "Missing-provider error/retry lines during setup: $errors"

echo "Installing a Node plugin through the panel without a runtime download"
plugin_url="http://$(docker inspect -f '{{.NetworkSettings.Networks.bridge.IPAddress}}' "$proxy")/plugin.tgz"
plan="$(panel_request api/native-plugins/plan --json "$(jq -cn --arg url "$plugin_url" '{source:$url}')" |
  jq -er '.plan_digest')"
install="$(jq -cn --arg url "$plugin_url" --arg plan "$plan" \
  '{action:"native_plugin_install",params:{source:$url,approve_plan:$plan,grant:["ui.view@1"]}}')"
panel_request api/actions/stream --json "$install" | jq -se 'last.type == "result"' >/dev/null
panel_request api/native-plugins | jq -e '
  .node_available and any(.plugins[]; .id == "hello-mixin-stable" and .activation.accepted == ["ui.view@1"])
' >/dev/null
check_plugin_view() {
  panel_request api/native-plugins/hello-mixin-stable/view | jq -e '
    .title == "Hello Mixin" and any(.blocks[]; .type == "text" and .body == "Hello, Mixin!")
  ' >/dev/null
}
check_plugin_view

echo "Adding the first provider through Nginx, then routing a request without a restart"
panel_request api/actions/stream --json "{
  \"action\":\"provider_add\",\"params\":{\"preset\":\"custom\",\"options\":{
    \"id\":\"first\",\"key\":\"synthetic-key\",\"base_url\":\"$upstream\",\"protocol\":\"openai_chat\",
    \"api_path\":\"/v1/chat/completions\",\"model\":[\"shared\"]}}}" |
  jq -se 'last.type == "result"' >/dev/null
check_gateway

echo "Checking a restart with the same /data volume and a new panel token"
previous_token="$token"
docker restart "$container" >/dev/null
wait_for_panel
[[ "$token" != "$previous_token" ]]
[[ "$(token="$previous_token" panel_request api/snapshot -o /dev/null -w '%{http_code}')" == 401 ]]
check_gateway
check_plugin_view

echo "Checking that malformed configuration remains a visible error"
docker exec "$container" sh -c 'printf "{" >"$1"' sh "$config_path"
docker restart "$container" >/dev/null
wait_for_panel
[[ "$(panel_request api/snapshot -o "$scratch/failure.json" -w '%{http_code}')" == 502 ]]
jq -e --arg path "$config_path" '
  .error.code == "operation_failed" and .error.reason == "invalid_configuration"
  and (.error.message | contains("parse " + $path + ":"))
  and (.error.diagnostic | contains("category=Eof line=1 column=1") and (contains($path) | not))
' "$scratch/failure.json" >/dev/null
# The panel and gateway bootstrap run independently. The diagnostic is stable
# across languages even when the CLI puts its summary on a separate line.
for _ in {1..50}; do
  logs="$(docker logs "$container" 2>&1)"
  [[ "$logs" == *"parse $config_path:"* ]] && break
  sleep 0.1
done
[[ "$logs" == *"parse $config_path:"* ]]

[[ "$errors" == 0 ]]
[[ "$(grep -c 'waiting for the first provider' <<<"$setup_log")" == 1 ]]
echo "Docker first-run smoke passed"
