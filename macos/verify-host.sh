#!/bin/bash
# Check both the ad hoc CI build and the final Developer ID signatures.
set -euo pipefail
dir=${1:?Expected the host directory}
for exe in roka roka-vm; do
  lipo "$dir/$exe" -verify_arch arm64
  codesign --verify --strict "$dir/$exe"
done
codesign --display --entitlements - --xml "$dir/roka-vm" | python3 -c '
import plistlib, sys
if plistlib.loads(sys.stdin.buffer.read()).get("com.apple.security.virtualization") is not True:
    sys.exit("Missing virtualization entitlement on roka-vm")
'
