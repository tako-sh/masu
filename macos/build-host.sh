#!/bin/bash
set -euo pipefail
test "$(uname -sm)" = 'Darwin arm64'
export MACOSX_DEPLOYMENT_TARGET=15.0
cargo build --release --locked -p masu --bin masu
mkdir -p dist
install -m755 target/release/masu dist/masu
swiftc -swift-version 5 -O -framework Virtualization macos/VM.swift -o dist/masu-vm
codesign --force --sign - --entitlements macos/entitlements.plist dist/masu-vm
codesign --verify --strict dist/masu-vm
dist/masu-vm --check
dist/masu --version
dist/masu machine status
