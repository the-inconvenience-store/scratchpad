#!/bin/zsh
set -euo pipefail

readonly PACKAGER_VERSION="0.11.8"
readonly PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"

cd "$PROJECT_ROOT"

if ! command -v cargo-packager >/dev/null 2>&1; then
    echo "Installing cargo-packager ${PACKAGER_VERSION}..."
    cargo install cargo-packager --version "$PACKAGER_VERSION" --locked
fi

installed_version="$(cargo packager --version)"
if [[ "$installed_version" != *"$PACKAGER_VERSION"* ]]; then
    echo "Expected cargo-packager ${PACKAGER_VERSION}, found: ${installed_version}" >&2
    echo "Install the pinned version with:" >&2
    echo "  cargo install cargo-packager --version ${PACKAGER_VERSION} --locked --force" >&2
    exit 1
fi

cargo packager --release

bundle=""
for candidate in \
    "$PROJECT_ROOT/target/release/Scratchpad.app" \
    "$PROJECT_ROOT/target/release/bundle/macos/Scratchpad.app" \
    "$PROJECT_ROOT/target/release/bundle/osx/Scratchpad.app"
do
    if [[ -d "$candidate" ]]; then
        bundle="$candidate"
        break
    fi
done

if [[ -z "$bundle" ]]; then
    bundle="$(find "$PROJECT_ROOT/target/release" -maxdepth 5 -type d -name Scratchpad.app -print -quit)"
fi

if [[ -z "$bundle" || ! -d "$bundle/Contents/MacOS" ]]; then
    echo "cargo-packager completed, but Scratchpad.app was not found under target/release." >&2
    exit 1
fi

echo
echo "Built ${bundle}"
