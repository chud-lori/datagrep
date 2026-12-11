#!/usr/bin/env bash
# Print the DATAGREP_ENGINE_PINS entries (<platform>/<engine>=<sha256>) for the sidecars in one build directory.
set -euo pipefail

if [[ $# -ne 2 ]]; then
    echo "usage: $0 <platform, e.g. linux-x86_64> <dir, e.g. dist/.sidecars/linux-amd64>" >&2
    exit 1
fi
platform="$1"
dir="$2"

shopt -s nullglob
for bin in "$dir"/datagrep-sidecar-*; do
    if command -v sha256sum >/dev/null 2>&1; then
        sum="$(sha256sum "$bin" | awk '{print $1}')"
    else
        sum="$(shasum -a 256 "$bin" | awk '{print $1}')"
    fi
    printf '%s/%s=%s\n' "$platform" "${bin##*/datagrep-sidecar-}" "$sum"
done
