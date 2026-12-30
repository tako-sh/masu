#!/bin/bash
# Build the same Apple Silicon bundle on Apple Silicon or Intel Macs.
set -euo pipefail
test "$(uname -s)" = Darwin
export MACOSX_DEPLOYMENT_TARGET=15.0
target=aarch64-apple-darwin
cargo build --release --locked -p roka --bin roka --target "$target"
mkdir -p dist
install -m755 "target/$target/release/roka" dist/roka
swiftc -target "arm64-apple-macosx$MACOSX_DEPLOYMENT_TARGET" -swift-version 5 -O \
    -import-objc-header macos/Transport.h -framework Virtualization macos/VM.swift -o dist/roka-vm
codesign --force --sign - dist/roka
codesign --force --sign - --entitlements macos/entitlements.plist dist/roka-vm
bash macos/verify-host.sh dist
if [[ $(uname -m) == arm64 ]]; then
    dist/roka-vm --check
    dist/roka --version
    dist/roka machine status
fi
