#!/usr/bin/env bash
# Builds the Debug app (Huroo Dev) and opens it in the background, listening for scripts/huroo.
# Arguments: HUROO_* variables for the app (HUROO_DIR=~/x HUROO_STATE=memory...), and
# --no-build to skip the build. A copy started earlier is quit first. Its output goes to
# build/run.log.
set -euo pipefail
cd "$(dirname "$0")/.."

readonly app="$PWD/build/DerivedData/Build/Products/Debug/Huroo.app"
readonly socket="${HUROO_CONTROL:-${TMPDIR:-/tmp}/huroo-control.sock}"
readonly log="$PWD/build/run.log"

build=true
envs=(--env "HUROO_CONTROL=$socket")
for arg in "$@"; do
  case $arg in
    --no-build) build=false ;;
    HUROO_*=*) envs+=(--env "$arg") ;;
    *) echo "usage: scripts/run.sh [--no-build] [HUROO_VAR=value...]" >&2; exit 2 ;;
  esac
done

if $build; then
  xcodebuild -project Huroo.xcodeproj -scheme Huroo -configuration Debug -destination "platform=macOS,arch=$(uname -m)" \
    -derivedDataPath build/DerivedData -allowProvisioningUpdates build | xcbeautify --quiet
fi

pkill -f "$app/Contents/MacOS/Huroo" && sleep 0.5 || true
rm -f "$socket"
mkdir -p build
open -n -a "$app" "${envs[@]}" --stdout "$log" --stderr "$log"
# Ready once a window is key: keys sent before that are lost. With the screen locked the app
# never becomes active, so a window shown for 2 s will do: the socket then acts without focus.
shown=0
for _ in $(seq 100); do
  state=$([[ -S $socket ]] && scripts/huroo state 2>/dev/null || true)
  if grep -q '"key" : true' <<<"$state" || { grep -q '"tabs"' <<<"$state" && ((++shown > 20)); }; then
    scripts/huroo wait >/dev/null
    echo "Huroo Dev is running: scripts/huroo help"
    exit 0
  fi
  sleep 0.1
done
echo "error: Huroo Dev shows no window after 10 s, see $log" >&2
exit 1
