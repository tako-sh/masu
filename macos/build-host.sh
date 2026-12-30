#!/bin/bash
# Build the same Apple Silicon bundle on Apple Silicon or Intel Macs.
set -euo pipefail
test "$(uname -s)" = Darwin
export MACOSX_DEPLOYMENT_TARGET=15.0
target=aarch64-apple-darwin
cargo build --release --locked -p masu --bin masu --target "$target"
mkdir -p dist
install -m755 "target/$target/release/masu" dist/masu
swiftc -target "arm64-apple-macosx$MACOSX_DEPLOYMENT_TARGET" -swift-version 5 -O \
    -import-objc-header macos/Transport.h -framework Virtualization macos/VM.swift -o dist/masu-vm
codesign --force --sign - dist/masu
codesign --force --sign - --entitlements macos/entitlements.plist dist/masu-vm
for exe in dist/masu dist/masu-vm; do
    lipo "$exe" -verify_arch arm64
    codesign --verify --strict "$exe"
done
if [[ $(uname -m) == arm64 ]]; then
    dist/masu-vm --check
    dist/masu --version
    dist/masu machine status
fi
