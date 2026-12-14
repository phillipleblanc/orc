#!/bin/bash
# Builds Orc's runtime for Linux hosts: dist/orc-runtime-linux-<arch>.tar.gz for x86_64 and arm64, each with
# Node.js, the frontend and its production dependencies, a static orc-holder, the launcher, orc for agents and
# the systemd user unit. The holder is cross-compiled with a swift.org toolchain and its static Linux SDK
# (ORC_LINUX_SWIFT names that toolchain's swift; Xcode's cannot use the SDK), and orc with Rust's musl
# targets (rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl). --offline builds from the caches
# an online build left.
set -euo pipefail
cd "$(dirname "$0")/.."
npm_flags=()
cargo_flags=(--locked)
if [[ "${1:-}" == --offline ]]; then
  npm_flags+=(--offline)
  cargo_flags+=(--offline)
elif [[ $# -gt 0 ]]; then
  echo 'Usage: bash scripts/build-linux-runtime.sh [--offline]' >&2; exit 1
fi
SWIFT="${ORC_LINUX_SWIFT:-$HOME/Library/Developer/Toolchains/swift-6.4.3-RELEASE.xctoolchain/usr/bin/swift}"
[[ -x "$SWIFT" ]] && "$SWIFT" sdk list 2>/dev/null | grep -q static-linux || {
  echo "Building for Linux needs a swift.org toolchain with its static Linux SDK; set ORC_LINUX_SWIFT to its swift." >&2; exit 1;
}
mkdir -p .build/deps dist
npm --prefix slim/frontend ci --no-audit --no-fund "${npm_flags[@]}"
node slim/frontend/scripts/build-chat-vendor.mjs
node slim/frontend/scripts/build-phone.mjs

for target in x86_64:x64:fd8e59d5a511510f6a298afb548f18c7d2b1be404d8b4a27d94fbe49f56cb2d6 \
              aarch64:arm64:6ad1325edbdb5649c379b75a237147a666c95d4f9ae8d340fef2d1575d289ad2; do
  IFS=: read -r swift_arch node_arch node_sha256 <<<"$target"
  python3 - .build/deps "$node_arch" "$node_sha256" <<'PY'
import hashlib, pathlib, sys, tarfile, urllib.request
root, arch, digest = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3]
name = f'node-v24.21.0-linux-{arch}'
archive = root / f'{name}.tar.xz'
if not archive.exists():
    urllib.request.urlretrieve(f'https://nodejs.org/dist/v24.21.0/{name}.tar.xz', archive)
assert hashlib.sha256(archive.read_bytes()).hexdigest() == digest, 'Node.js checksum mismatch'
target = root / name
if not (target / 'bin/node').exists():
    with tarfile.open(archive) as tar:
        members = [m for m in tar.getmembers() if m.name in (f'{name}/bin/node', f'{name}/LICENSE')]
        for member in members:
            member.name = member.name.removeprefix(f'{name}/')
        tar.extractall(target, members=members, filter='data')
PY
  "$SWIFT" build -c release --package-path slim/holder --scratch-path slim/holder/.build/linux \
    --swift-sdk "$swift_arch-swift-linux-musl" -Xswiftc -gnone -Xlinker --strip-all
  (cd cli && cargo build --release "${cargo_flags[@]}" --target "$swift_arch-unknown-linux-musl")
  stage="$(mktemp -d "$(pwd)/.build/linux-runtime.XXXXXX")"
  runtime="$stage/runtime"
  mkdir -p "$runtime/frontend" "$runtime/licenses"
  cp ".build/deps/node-v24.21.0-linux-$node_arch/bin/node" "$runtime/node"
  cp ".build/deps/node-v24.21.0-linux-$node_arch/LICENSE" "$runtime/licenses/Node.js.txt"
  cp "slim/holder/.build/linux/out/Products/Release-staticlinux-$swift_arch/orc-holder" "$runtime/orc-holder"
  cp slim/orc-runtime "$runtime/orc-runtime"
  cp "cli/target/$swift_arch-unknown-linux-musl/release/orc" "$runtime/orc"
  cp slim/linux/orc-runtime.service "$runtime/orc-runtime.service"
  chmod 755 "$runtime/orc-runtime" "$runtime/orc"
  cp slim/frontend/package.json slim/frontend/package-lock.json "$runtime/frontend/"
  rsync -a slim/frontend/src/ "$runtime/frontend/src/"
  rsync -a slim/frontend/build/ "$runtime/frontend/build/"
  # The frontend's dependencies are plain JavaScript, so the Mac's install serves Linux as well.
  npm --prefix "$runtime/frontend" ci --omit=dev --no-audit --no-fund "${npm_flags[@]}"
  # No macOS metadata: GNU tar on the host would warn about it.
  COPYFILE_DISABLE=1 tar --no-mac-metadata --no-xattrs -C "$stage" -czf "dist/orc-runtime-linux-$node_arch.tar.gz" runtime
  rm -rf "$stage"
  printf 'Built %s/dist/orc-runtime-linux-%s.tar.gz\n' "$(pwd)" "$node_arch"
done
