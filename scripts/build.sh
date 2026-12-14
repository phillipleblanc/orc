#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
ORC_BOOTSTRAP_FLAGS=()
ORC_NPM_FLAGS=()
ORC_CARGO_FLAGS=(--locked)
if [[ "${1:-}" == --offline ]]; then
  ORC_BOOTSTRAP_FLAGS+=(--offline)
  ORC_NPM_FLAGS+=(--offline)
  ORC_CARGO_FLAGS+=(--offline)
  [[ -f .build/deps/sodium/lib/libsodium.a && -f .build/deps/ghostty-build-v3.complete ]] || {
    echo 'Offline builds require the prepared libsodium and Ghostty caches. Build once online first.' >&2; exit 1;
  }
elif [[ $# -gt 0 ]]; then
  echo 'Usage: bash scripts/build.sh [--offline]' >&2; exit 1
fi
bash scripts/bootstrap-sodium.sh
bash scripts/bootstrap-ghostty.sh
bash scripts/bootstrap-node.sh "${ORC_BOOTSTRAP_FLAGS[@]}"
bash scripts/build-icon.sh
npm --prefix WebMarkdown ci --no-audit --no-fund "${ORC_NPM_FLAGS[@]}"
npm --prefix WebMarkdown run build
npm --prefix slim/frontend ci --no-audit --no-fund "${ORC_NPM_FLAGS[@]}"
node slim/frontend/scripts/build-chat-vendor.mjs
node slim/frontend/scripts/build-phone.mjs
swift build -c release
swift build -c release --package-path slim/holder
# orc for this Mac, and for Linux on its architecture for sandbox machines (rustup target add <arch>-unknown-linux-musl).
ORC_LINUX_TARGET="$(uname -m | sed 's/arm64/aarch64/')-unknown-linux-musl"
# From cli/, whose .cargo/config.toml links the Linux targets with rust-lld.
(cd cli && cargo build --release "${ORC_CARGO_FLAGS[@]}" && cargo build --release "${ORC_CARGO_FLAGS[@]}" --target "$ORC_LINUX_TARGET")
# The runtime for Linux hosts, which `orc host add` installs (see build-linux-runtime.sh for what it needs).
bash scripts/build-linux-runtime.sh "${ORC_BOOTSTRAP_FLAGS[@]}"
ORC_BIN="$(swift build -c release --show-bin-path)"
ORC_HOLDER_BIN="$(swift build -c release --package-path slim/holder --show-bin-path)"
ORC_PACKAGE_DIR="$(mktemp -d "$(pwd)/.build/orc-package.XXXXXX")"
trap 'rm -rf "$ORC_PACKAGE_DIR"' EXIT
ORC_APP="$ORC_PACKAGE_DIR/Orc.app"
mkdir -p "$ORC_APP/Contents/MacOS" "$ORC_APP/Contents/Resources"
cp "$ORC_BIN/OrcDesktop" "$ORC_APP/Contents/MacOS/Orc"
cp cli/target/release/orc "$ORC_APP/Contents/Resources/orc"
cp Resources/Info.plist "$ORC_APP/Contents/Info.plist"
cp Resources/terminal.conf "$ORC_APP/Contents/Resources/"
ditto pi "$ORC_APP/Contents/Resources/pi"
ORC_ICON_NAME="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIconName' dist/icon/Info.plist)"
cp dist/icon/Assets.car "dist/icon/$ORC_ICON_NAME.icns" "$ORC_APP/Contents/Resources/"
/usr/libexec/PlistBuddy -c "Set :CFBundleIconFile $ORC_ICON_NAME" -c "Set :CFBundleIconName $ORC_ICON_NAME" "$ORC_APP/Contents/Info.plist"
mkdir -p "$ORC_APP/Contents/Resources/MarkdownView"
rsync -a --delete "dist/MarkdownView/" "$ORC_APP/Contents/Resources/MarkdownView/"
mkdir -p "$ORC_APP/Contents/Resources/licenses"
cp .build/deps/ghostty-1.3.1/LICENSE "$ORC_APP/Contents/Resources/licenses/Ghostty.txt"
cp .build/deps/libsodium-1.0.22/LICENSE "$ORC_APP/Contents/Resources/licenses/libsodium.txt"
cp .build/deps/node-v24.21.0/LICENSE "$ORC_APP/Contents/Resources/licenses/Node.js.txt"
rsync -a .build/deps/ghostty-1.3.1/zig-out/share/ghostty/ "$ORC_APP/Contents/Resources/ghostty/"
mkdir -p "$ORC_APP/Contents/Resources/Linux"
cp dist/orc-runtime-linux-x64.tar.gz dist/orc-runtime-linux-arm64.tar.gz "$ORC_APP/Contents/Resources/Linux/"
# The runtime: Node.js, the frontend with its production dependencies, the holder and a launcher.
ORC_RUNTIME="$ORC_APP/Contents/Resources/Runtime"
mkdir -p "$ORC_RUNTIME/frontend"
cp .build/deps/node-v24.21.0/bin/node "$ORC_RUNTIME/node"
cp "$ORC_HOLDER_BIN/orc-holder" "$ORC_RUNTIME/orc-holder"
cp "cli/target/$ORC_LINUX_TARGET/release/orc" "$ORC_RUNTIME/orc-linux"
cp slim/orc-runtime "$ORC_RUNTIME/orc-runtime"
cp slim/frontend/package.json slim/frontend/package-lock.json "$ORC_RUNTIME/frontend/"
rsync -a slim/frontend/src/ "$ORC_RUNTIME/frontend/src/"
rsync -a --delete slim/frontend/build/ "$ORC_RUNTIME/frontend/build/"
npm --prefix "$ORC_RUNTIME/frontend" ci --omit=dev --no-audit --no-fund "${ORC_NPM_FLAGS[@]}"
# Orc Runtime, the app the runtime runs under. Its extension keeps Launch Services from registering this copy;
# Orc registers the copies it makes in each runtime profile. A fixed output name keeps the build reproducible.
ORC_RUNTIME_APP="$ORC_APP/Contents/Helpers/Orc Runtime.helper"
mkdir -p "$ORC_RUNTIME_APP/Contents/MacOS" "$ORC_RUNTIME_APP/Contents/Resources"
clang -O2 -Wall -Wextra -Werror -mmacosx-version-min=14.0 -o "$ORC_RUNTIME_APP/Contents/MacOS/Orc Runtime" slim/runtime-app/main.c
cp slim/runtime-app/Info.plist "$ORC_RUNTIME_APP/Contents/Info.plist"
cp "dist/icon/$ORC_ICON_NAME.icns" "$ORC_RUNTIME_APP/Contents/Resources/"
/usr/libexec/PlistBuddy -c "Add :CFBundleIconFile string $ORC_ICON_NAME" "$ORC_RUNTIME_APP/Contents/Info.plist"
codesign --force --sign - "$ORC_RUNTIME_APP"
codesign --force --sign - "$ORC_RUNTIME/orc-holder"
codesign --verify --strict "$ORC_RUNTIME/node"
codesign --force --sign - "$ORC_APP/Contents/Resources/orc"
codesign --force --sign - "$ORC_APP"
touch "$ORC_APP"
python3 scripts/package-orc.py "$ORC_APP" --output "$(pwd)/dist/Orc.app"
printf 'Built %s/dist/Orc.app\n' "$(pwd)"
