#!/bin/bash
# Build this fork's app, with the matching server source inside it. See docs/remote-bridge.md.
#
#   build-mac.sh             build
#   build-mac.sh --install   build, then replace "CC Switch.app" in /Applications
#   build-mac.sh --pack      only pack the server source into release/remote-bridge
set -euo pipefail
cd "$(dirname "$0")/../.."
bundle=release/remote-bridge

sha256() { if command -v shasum >/dev/null; then shasum -a 256; else sha256sum; fi; }

# The build id names exactly the files the server compiles, committed or not. Changes to the user
# interface alone keep the id, so the server is left alone.
pack() {
    local paths=() path index tree build
    while IFS= read -r path; do paths+=("$path"); done <scripts/remote-bridge/payload-paths.txt
    index=$(mktemp)
    # Work on a copy of the index, so that nothing gets staged.
    cp "$(git rev-parse --git-path index)" "$index"
    GIT_INDEX_FILE=$index git add -A -- "${paths[@]}"
    tree=$(GIT_INDEX_FILE=$index git write-tree)
    rm -f "$index"
    build=$(git ls-tree -r "$tree" -- "${paths[@]}" | sha256 | cut -c1-16)
    mkdir -p "$bundle"
    git archive --format=tar "$tree" "${paths[@]}" | gzip -n -9 >"$bundle/server.tar.gz"
    echo "$build" >"$bundle/build-id"
    echo "Server source: build $build, $(du -h "$bundle/server.tar.gz" | cut -f1)"
}

pack
if [ "${1:-}" = --pack ]; then exit; fi

pnpm install --frozen-lockfile
pnpm tauri build --bundles app --config src-tauri/tauri.fork.conf.json
app="${CARGO_TARGET_DIR:-src-tauri/target}/release/bundle/macos/CC Switch.app"
if [ "${1:-}" = --install ]; then
    osascript -e 'quit app "CC Switch"' >/dev/null 2>&1 || true
    ditto "$app" "/Applications/CC Switch.app"
    app="/Applications/CC Switch.app"
fi
echo "Built: $app"
