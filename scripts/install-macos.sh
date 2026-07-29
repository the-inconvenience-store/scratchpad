#!/bin/zsh
set -euo pipefail

readonly PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
readonly DESTINATION="/Applications/Scratchpad.app"
readonly STAGING="/Applications/.Scratchpad.app.installing"
readonly BACKUP="/Applications/.Scratchpad.app.previous"

"$PROJECT_ROOT/scripts/package-macos.sh"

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
    echo "Refusing to install: the generated Scratchpad.app bundle is invalid." >&2
    exit 1
fi

if pgrep -x scratchpad >/dev/null 2>&1 || pgrep -x Scratchpad >/dev/null 2>&1; then
    echo "Quit Scratchpad before installing an update, then run cargo install-app again." >&2
    exit 1
fi

if [[ ! -w "/Applications" ]]; then
    echo "Your account cannot write to /Applications." >&2
    echo "Run this task from an administrator account." >&2
    exit 1
fi

# These fixed paths are intentionally guarded before any replacement occurs.
if [[ "$DESTINATION" != "/Applications/Scratchpad.app" ||
      "$STAGING" != "/Applications/.Scratchpad.app.installing" ||
      "$BACKUP" != "/Applications/.Scratchpad.app.previous" ]]; then
    echo "Refusing to install to an unexpected path." >&2
    exit 1
fi

rm -rf "$STAGING"
ditto "$bundle" "$STAGING"

if [[ ! -d "$STAGING/Contents/MacOS" ]]; then
    echo "The staged application bundle is invalid." >&2
    rm -rf "$STAGING"
    exit 1
fi

rm -rf "$BACKUP"
if [[ -d "$DESTINATION" ]]; then
    mv "$DESTINATION" "$BACKUP"
fi

if ! mv "$STAGING" "$DESTINATION"; then
    if [[ -d "$BACKUP" ]]; then
        mv "$BACKUP" "$DESTINATION"
    fi
    exit 1
fi

rm -rf "$BACKUP"
touch "$DESTINATION"

echo
echo "Installed ${DESTINATION}"
echo "Open it with: open -a Scratchpad"
