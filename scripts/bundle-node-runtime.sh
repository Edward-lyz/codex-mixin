#!/usr/bin/env bash
# Stage the pinned Node executable and its license for a desktop package.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
case "$1" in
  aarch64-apple-darwin) suffix=darwin-arm64.tar.gz ;;
  x86_64-apple-darwin) suffix=darwin-x64.tar.gz ;;
  aarch64-unknown-linux-gnu) suffix=linux-arm64.tar.xz ;;
  x86_64-unknown-linux-gnu) suffix=linux-x64.tar.xz ;;
  *) echo "No bundled Node.js runtime for $1" >&2; exit 1 ;;
esac
destination="$2"
read -r hash archive < <(awk -v suffix="-$suffix" 'substr($2, length($2) - length(suffix) + 1) == suffix {print; exit}' "$ROOT_DIR/scripts/node-runtime.sha256")
directory="${archive%.tar.*}"
version="${directory#node-}"
version="${version%%-*}"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/mixin-node.XXXXXX")"
trap 'rm -rf -- "$scratch"' EXIT
curl --fail --silent --show-error --location --retry 2 --max-time 120 \
  --output "$scratch/$archive" "https://nodejs.org/dist/$version/$archive"
(
  cd "$scratch"
  case "$suffix" in
    darwin-*) printf '%s  %s\n' "$hash" "$archive" | shasum -a 256 -c - ;;
    linux-*) printf '%s  %s\n' "$hash" "$archive" | sha256sum -c - ;;
  esac
  tar -xf "$archive" "$directory/bin/node" "$directory/LICENSE"
)
install -d "$destination"
install -m 0755 "$scratch/$directory/bin/node" "$destination/node"
install -m 0644 "$scratch/$directory/LICENSE" "$destination/LICENSE"
