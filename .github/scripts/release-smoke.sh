#!/usr/bin/env bash
set -euo pipefail

app=$1 version=$2 notarize=$3
plist="$app/Contents/Info.plist"
codesign --verify --deep --strict --verbose=2 "$app"
for key in CFBundleShortVersionString CFBundleVersion; do
  actual=$(/usr/libexec/PlistBuddy -c "Print :$key" "$plist")
  if [[ "$actual" != "$version" ]]; then
    echo "::error::Voxi.app $key is $actual, expected $version"
    exit 1
  fi
done

if [[ "$notarize" == true ]]; then
  xcrun stapler validate "$app"
  spctl -a -vv --type execute "$app"
fi
if [[ "${4:-}" == --verify-only ]]; then exit 0; fi

executable=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$plist")
smoke_home=$(mktemp -d)
pid=
cleanup() {
  if [[ -n "$pid" ]]; then
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  rm -rf -- "$smoke_home"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Use a fresh Voxi profile and its existing override to skip the background
# model download. Direct launch tests the signed executable by its own PID.
HOME="$smoke_home" VOXI_PLAN_MODEL_DIR="$smoke_home" \
  "$app/Contents/MacOS/$executable" > "$smoke_home/launch.log" 2>&1 &
pid=$!
sleep 5
if ! kill -0 "$pid" 2>/dev/null; then
  status=0
  wait "$pid" || status=$?
  pid=
  cat "$smoke_home/launch.log"
  echo "::error::Voxi exited during startup (status $status)"
  exit 1
fi
echo "Voxi stayed running for 5 seconds"
