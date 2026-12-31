#!/usr/bin/env bash
# Build a Developer-ID-signed, clearly marked TEST build of Sagascript on this Mac,
# without GitHub runners. Apple Silicon macOS only.
#
#   scripts/local-test-build.sh [--label NAME] [--output-dir DIR] [--allow-dirty]
#                               [--skip-npm-ci] [--jobs N] [--notarize]
#
# What it does (the local counterpart of .github/workflows/test-build.yml):
#   1. refuses to run unless a Developer ID Application identity for team 7C6WF6GFZ4 is in
#      the keychain. macOS ties microphone/Accessibility permissions to the signing
#      identity, so it never falls back to another certificate or ad-hoc signing;
#   2. builds the frontend and the Core ML engine host, signs the host (hardened runtime);
#   3. builds Sagascript.app with Tauri, signed with the same identity (hardened runtime,
#      audio-input entitlement from Entitlements.plist);
#   4. verifies signature, team, bundle identity, version and engine-host revision, and
#      starts the app once in an isolated settings directory (it never touches real
#      user settings);
#   5. copies the result to DIR/Sagascript-TEST-<label>-<sha>/ and prints the path.
#
# The app keeps the bundle id ai.gille.sagascript, so it shares settings (auto_paste etc.)
# and the granted permissions with the installed app. It is NOT installed over
# /Applications/Sagascript.app; quit the installed app before opening the test copy
# (single-instance), and install by hand when you want to.
#
# The machine stays usable: the whole build runs at the lowest CPU/IO priority
# (nice 19 + taskpolicy -b) and with limited parallelism (default: half the cores).
#
# No tag, no release, no updater key: the test build has the updater disabled.
# Notarization is off by default (a locally built app carries no quarantine flag, so
# Gatekeeper does not block it). --notarize needs APPLE_API_ISSUER, APPLE_API_KEY and
# APPLE_API_KEY_PATH in the environment.
set -euo pipefail

TEAM_ID=7C6WF6GFZ4
LABEL=local
OUTPUT_DIR="$HOME/Sagascript-TEST"
ALLOW_DIRTY=false
SKIP_NPM_CI=false
NOTARIZE=false
ORIG_ARGS=("$@")
JOBS=$(( $(sysctl -n hw.ncpu) / 2 ))
(( JOBS >= 1 )) || JOBS=1

usage() { sed -n '2,34p' "$0" | sed 's/^# \{0,1\}//'; }

while [[ $# -gt 0 ]]; do
  case $1 in
    --label) LABEL=${2:?--label needs a value}; shift 2 ;;
    --output-dir) OUTPUT_DIR=${2:?--output-dir needs a value}; shift 2 ;;
    --jobs) JOBS=${2:?--jobs needs a value}; shift 2 ;;
    --allow-dirty) ALLOW_DIRTY=true; shift ;;
    --skip-npm-ci) SKIP_NPM_CI=true; shift ;;
    --notarize) NOTARIZE=true; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

[[ "$LABEL" =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,39}$ ]] || {
  echo "Label must be 1-40 letters, digits, dots, underscores or hyphens." >&2; exit 2; }
[[ "$JOBS" =~ ^[1-9][0-9]*$ ]] || { echo "--jobs must be a positive integer." >&2; exit 2; }
[[ "$(uname -s)" == Darwin && "$(uname -m)" == arm64 ]] || {
  echo "This script builds the Apple Silicon macOS app and must run on an arm64 Mac." >&2; exit 1; }

# Re-run ourselves at the lowest priority so the build leaves live dictation alone.
if [[ -z ${SAGASCRIPT_LOCAL_BUILD_NICE:-} ]]; then
  export SAGASCRIPT_LOCAL_BUILD_NICE=1
  exec nice -n 19 taskpolicy -b "$0" "${ORIG_ARGS[@]}"
fi

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$REPO_ROOT"

# --- 1. signing identity -------------------------------------------------------------
identity=$(security find-identity -v -p codesigning \
  | awk -v team="($TEAM_ID)" '/Developer ID Application:/ && index($0, team) { print $2; exit }')
if [[ -z "$identity" ]]; then
  cat >&2 <<EOF
No valid "Developer ID Application" identity for team $TEAM_ID in the keychain.
Not signing with anything else: permissions (microphone, Accessibility) belong to the
signing identity, so a test build signed differently would lose the granted permissions.
Install the Developer ID certificate with its private key in the login keychain, then
re-run. Check with: security find-identity -v -p codesigning
EOF
  exit 1
fi
export APPLE_SIGNING_IDENTITY=$identity

# --- tree state ----------------------------------------------------------------------
sha=$(git rev-parse HEAD)
short=${sha:0:7}
if [[ -n "$(git status --porcelain --untracked-files=no)" ]]; then
  $ALLOW_DIRTY || { echo "Working tree has uncommitted changes; commit them or pass --allow-dirty." >&2; exit 1; }
  echo "WARNING: building a dirty tree; the build identity will say so."
fi
version=$(node -p "require('./package.json').version")
echo "Building TEST '$LABEL' of $short (version $version), signing identity $identity, $JOBS cargo jobs"

export CARGO_BUILD_JOBS=$JOBS
export CMAKE_BUILD_PARALLEL_LEVEL=$JOBS
# On a clean tree the build identity is the commit. On a dirty tree leave it unset, so
# src-tauri/build.rs derives "<hash>-dirty" itself and the tray, Settings and CLI --version
# keep telling the modified build apart from the clean one.
if [[ -z "$(git status --porcelain --untracked-files=no)" ]]; then
  export SAGASCRIPT_GIT_HASH=$short
else
  unset SAGASCRIPT_GIT_HASH SAGASCRIPT_SOURCE_DIRTY_INPUT
fi
export SAGASCRIPT_BUILD_DATE=$(date -u +%F)

# --- 2. frontend and engine host -----------------------------------------------------
$SKIP_NPM_CI || npm ci
npm run release:check
./scripts/stage-engine-host.sh
codesign --force --options runtime --timestamp --sign "$identity" build/engine-host/sagascript-engine-host
codesign --verify --strict --verbose=2 build/engine-host/sagascript-engine-host
./scripts/check-engine-host-identity.sh build/engine-host/sagascript-engine-host "$sha"
npm run build

# --- 3. app --------------------------------------------------------------------------
if $NOTARIZE; then
  : "${APPLE_API_ISSUER:?--notarize needs APPLE_API_ISSUER}"
  : "${APPLE_API_KEY:?--notarize needs APPLE_API_KEY}"
  : "${APPLE_API_KEY_PATH:?--notarize needs APPLE_API_KEY_PATH}"
else
  unset APPLE_API_ISSUER APPLE_API_KEY APPLE_API_KEY_PATH APPLE_ID APPLE_PASSWORD APPLE_TEAM_ID
fi
unset SAGASCRIPT_UPDATER_PUBKEY SAGASCRIPT_REQUIRE_UPDATER_PUBKEY TAURI_SIGNING_PRIVATE_KEY

npx tauri build --ci --bundles app --target aarch64-apple-darwin \
  --config scripts/tauri-ci-prebuilt.json --config scripts/tauri-engine-host-bundle.json

app_src="src-tauri/target/aarch64-apple-darwin/release/bundle/macos/Sagascript.app"
[[ -d "$app_src" ]] || { echo "Build produced no $app_src" >&2; exit 1; }

# --- 4. verify -----------------------------------------------------------------------
codesign --verify --deep --strict --verbose=2 "$app_src"
details=$(codesign -d --verbose=4 --entitlements - "$app_src" 2>&1)
grep -q "^TeamIdentifier=$TEAM_ID$" <<<"$details" || { echo "App is not signed by team $TEAM_ID" >&2; exit 1; }
grep -Eq 'flags=0x10000\(runtime\)' <<<"$details" || { echo "App lacks the hardened runtime" >&2; exit 1; }
grep -q "com.apple.security.device.audio-input" <<<"$details" || { echo "App lacks the audio-input entitlement" >&2; exit 1; }
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app_src/Contents/Info.plist")" == ai.gille.sagascript ]] \
  || { echo "Unexpected bundle identifier" >&2; exit 1; }
[[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$app_src/Contents/Info.plist")" == "$version" ]] \
  || { echo "Unexpected bundle version" >&2; exit 1; }
codesign --verify --strict "$app_src/Contents/Resources/EngineHost/sagascript-engine-host"
./scripts/check-engine-host-identity.sh "$app_src/Contents/Resources/EngineHost/sagascript-engine-host" "$sha"
if $NOTARIZE; then xcrun stapler validate "$app_src"; fi
# A running Sagascript (e.g. the installed one) makes a second instance hand over and exit,
# which the startup smoke would misreport as a crash; skip it then, loudly.
if pgrep -x sagascript >/dev/null; then
  echo "WARNING: Sagascript is running; skipping the startup smoke (single-instance). Quit it and re-run for the smoke." >&2
else
  node scripts/smoke-signed-app-start.mjs "$app_src"
fi

# --- 5. hand over --------------------------------------------------------------------
dest="$OUTPUT_DIR/Sagascript-TEST-$LABEL-$short"
rm -rf "$dest"
mkdir -p "$dest"
ditto "$app_src" "$dest/Sagascript.app"
cat > "$dest/README-TEST-BUILD.txt" <<EOF
Sagascript TEST build (not a release)
label:     $LABEL
version:   $version
revision:  $sha
built:     $(date -u +%FT%TZ) on $(hostname -s)
signed:    Developer ID Application, team $TEAM_ID, hardened runtime
notarized: $($NOTARIZE && echo yes || echo "no (local build; no quarantine flag, Gatekeeper does not block it)")
updater:   disabled
bundle id: ai.gille.sagascript (shares settings and permissions with the installed app)

Quit the installed Sagascript first, then open this Sagascript.app. To install it, replace
/Applications/Sagascript.app yourself. The tray menu and Settings show the revision.
EOF
echo
echo "Done: $dest/Sagascript.app"
