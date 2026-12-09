#!/usr/bin/env bash
# Build EluGate Conduit macOS installers (.app and .dmg).
#
# Usage:
#   ./build-macos.sh [options]
#
# Options:
#   --arch universal|arm64|x64   Target CPU (default: universal = Apple Silicon + Intel)
#   --skip-install               Skip "npm ci" (use the existing node_modules)
#   --skip-tests                 Skip "npm test" and the Rust unit tests
#   --output DIR                 Where to copy the finished installers (default: ./installers)
#   -h, --help                   Show this help
#
# Signing:
#   By default the app is ad-hoc signed (APPLE_SIGNING_IDENTITY="-"), the same
#   as the GitHub release workflow. To sign with a Developer ID certificate,
#   export APPLE_SIGNING_IDENTITY (and the notarization variables Tauri
#   documents) before running this script.
#
# Written for the bash 3.2 that ships with macOS.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

ARCH="universal"
SKIP_INSTALL=0
SKIP_TESTS=0
OUTPUT_DIR="$ROOT/installers"

step() { printf '\n\033[36m==> %s\033[0m\n' "$1"; }
fail() { printf '\n\033[31mERROR: %s\033[0m\n' "$1" >&2; exit 1; }
usage() { sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'; }
run() { printf '\033[90m> %s\033[0m\n' "$*"; "$@"; }

while [ $# -gt 0 ]; do
  case "$1" in
    --arch) [ $# -ge 2 ] || fail "--arch needs a value"; ARCH="$2"; shift 2 ;;
    --arch=*) ARCH="${1#*=}"; shift ;;
    --skip-install) SKIP_INSTALL=1; shift ;;
    --skip-tests) SKIP_TESTS=1; shift ;;
    --output) [ $# -ge 2 ] || fail "--output needs a value"; OUTPUT_DIR="$2"; shift 2 ;;
    --output=*) OUTPUT_DIR="${1#*=}"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage; fail "Unknown option: $1" ;;
  esac
done

case "$ARCH" in
  universal)
    RUST_TARGETS="aarch64-apple-darwin x86_64-apple-darwin"
    TAURI_TARGET="universal-apple-darwin" ;;
  arm64|aarch64)
    RUST_TARGETS="aarch64-apple-darwin"
    TAURI_TARGET="aarch64-apple-darwin" ;;
  x64|x86_64|intel)
    RUST_TARGETS="x86_64-apple-darwin"
    TAURI_TARGET="x86_64-apple-darwin" ;;
  *) fail "Unknown --arch '$ARCH'. Use universal, arm64 or x64." ;;
esac

[ "$(uname -s)" = "Darwin" ] || fail "This script builds macOS installers and must run on macOS. Use build-windows.ps1 on Windows."

step "Checking toolchain"
command -v node  >/dev/null 2>&1 || fail "node was not found. Install Node.js 22 LTS or newer (https://nodejs.org/ or 'brew install node')."
command -v npm   >/dev/null 2>&1 || fail "npm was not found. It ships with Node.js."
command -v cargo >/dev/null 2>&1 || fail "cargo was not found. Install Rust with rustup: https://rustup.rs/"
xcode-select -p >/dev/null 2>&1 || fail "Xcode Command Line Tools are missing. Run: xcode-select --install"

NODE_MAJOR="$(node --version | sed 's/^v//' | cut -d. -f1)"
[ "$NODE_MAJOR" -ge 18 ] || fail "Node.js $(node --version) is too old. Install Node.js 22 LTS or newer."
echo "node  $(node --version)"
echo "npm   $(npm --version)"
echo "cargo $(cargo --version)"

if command -v rustup >/dev/null 2>&1; then
  # shellcheck disable=SC2086 # RUST_TARGETS is a space-separated list
  run rustup target add $RUST_TARGETS
else
  echo "rustup not found; make sure these Rust targets are installed: $RUST_TARGETS"
fi

if [ "$SKIP_INSTALL" -eq 0 ]; then
  step "Installing npm dependencies (npm ci)"
  run npm ci
fi

if [ "$SKIP_TESTS" -eq 0 ]; then
  step "Running tests"
  run npm test
  run cargo test --locked --manifest-path src-tauri/Cargo.toml --lib
fi

STAMP="$(mktemp -t elugate-build)"
trap 'rm -f "$STAMP"' EXIT
step "Building installers ($ARCH)"
# Ad-hoc signing unless the caller provides a real identity.
export APPLE_SIGNING_IDENTITY="${APPLE_SIGNING_IDENTITY:--}"
# "tauri build" runs "npm run build" (tsc + vite) before compiling Rust.
run npm run tauri build -- --target "$TAURI_TARGET" --bundles app,dmg -- --locked

step "Collecting installers"
BUNDLE_DIR="$ROOT/src-tauri/target/$TAURI_TARGET/release/bundle"
mkdir -p "$OUTPUT_DIR"
FOUND=0
for dmg in "$BUNDLE_DIR"/dmg/*.dmg; do
  [ -e "$dmg" ] || continue
  [ "$dmg" -nt "$STAMP" ] || continue  # skip leftovers from older builds
  cp -f "$dmg" "$OUTPUT_DIR/"
  shasum -a 256 "$OUTPUT_DIR/$(basename "$dmg")" | sed "s|$OUTPUT_DIR/||"
  FOUND=1
done
for app in "$BUNDLE_DIR"/macos/*.app; do
  [ -d "$app" ] || continue
  rm -rf "$OUTPUT_DIR/$(basename "$app")"
  cp -R "$app" "$OUTPUT_DIR/"
  echo "copied $(basename "$app")"
done
[ "$FOUND" -eq 1 ] || fail "No .dmg found under $BUNDLE_DIR/dmg."

printf '\n\033[32mDone. Installers are in: %s\033[0m\n' "$OUTPUT_DIR"
if [ "$APPLE_SIGNING_IDENTITY" = "-" ]; then
  echo "Note: the app is only ad-hoc signed and not notarized. On another Mac, Gatekeeper may block it;"
  echo "      right-click the app and choose Open, or run: xattr -dr com.apple.quarantine \"/Applications/EluGate Conduit.app\""
fi
