#!/usr/bin/env bash
# Exercise the image's default command with published ports and a disposable
# /data volume. Only the synthetic upstream runs on the Linux Docker host.
set -euo pipefail

image="${1:?usage: smoke-docker-startup.sh <image>}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
scratch="$(mktemp -d)"
container="" volume="" upstream_pid=""
cleanup() {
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
  -e CODEX_GATEWAY_MODEL_METADATA=/metadata.json "$image")"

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
panel_request api/snapshot |
  jq -e '.status.configured == false and .providers == [] and any(.provider_catalog.presets[]; .id == "custom")' >/dev/null
if curl -fs --max-time 2 "$gateway/healthz" >/dev/null; then
  echo "Gateway reported ready without a provider" >&2
  exit 1
fi
# Cross two of the old five-second retries before committing the first provider.
sleep 11
setup_log="$(docker logs "$container" 2>&1)"
errors="$(grep -cE 'provider configuration is (missing|empty)|gateway not started yet' <<<"$setup_log" || true)"
echo "Missing-provider error/retry lines during setup: $errors"

echo "Adding the first provider via the panel, then routing a request without a restart"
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
check_gateway

echo "Checking that malformed configuration remains a visible error"
docker exec "$container" sh -c 'printf "{" >"$HOME/.codex-mixin/config.json"'
docker restart "$container" >/dev/null
wait_for_panel
[[ "$(panel_request api/snapshot -o /dev/null -w '%{http_code}')" == 502 ]]
# The panel and the gateway bootstrap run independently.
for _ in {1..50}; do
  logs="$(docker logs "$container" 2>&1)"
  [[ "$logs" == *"Error: parse "* ]] && break
  sleep 0.1
done
[[ "$logs" == *"Error: parse "* ]]

[[ "$errors" == 0 ]]
[[ "$(grep -c 'waiting for the first provider' <<<"$setup_log")" == 1 ]]
echo "Docker first-run smoke passed"
