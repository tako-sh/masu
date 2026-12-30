#!/bin/bash
# Sign the tested ARM64 host artifact without compiling or running its contents.
set +x
set -euo pipefail
umask 077

: "${APPLE_DEVELOPER_ID_P12_BASE64:?Missing Developer ID keypair}"
: "${APPLE_DEVELOPER_ID_P12_PASSWORD:?Missing Developer ID password}"
: "${APPLE_NOTARY_KEY_P8_BASE64:?Missing App Store Connect private key}"
: "${APPLE_NOTARY_KEY_ID:?Missing App Store Connect key ID}"
: "${APPLE_NOTARY_ISSUER_ID:?Missing App Store Connect issuer ID}"
export -n APPLE_DEVELOPER_ID_P12_BASE64 APPLE_DEVELOPER_ID_P12_PASSWORD \
  APPLE_NOTARY_KEY_P8_BASE64 APPLE_NOTARY_KEY_ID APPLE_NOTARY_ISSUER_ID
[[ $(uname -s) == Darwin && -f host.tgz ]]

work=$(mktemp -d "${RUNNER_TEMP:?}/roka-sign.XXXXXXXX")
keychain="$work/signing.keychain-db"
cleanup() {
  local status=$?
  if [[ -e "$keychain" ]]; then
    security delete-keychain "$keychain" || status=1
  fi
  rm -rf "$work" || status=1
  exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir "$work/host"
for exe in roka roka-vm; do
  tar -xOzf host.tgz "$exe" > "$work/host/$exe"
  chmod 755 "$work/host/$exe"
  lipo "$work/host/$exe" -verify_arch arm64
  codesign --verify --strict "$work/host/$exe"
done

password=$(openssl rand -hex 32)
security create-keychain -p "$password" "$keychain"
security unlock-keychain -p "$password" "$keychain"
# Use the same identity search for security and codesign. This hosted job
# has its own disposable user account and needs only the release keychain.
security list-keychains -d user -s "$keychain"
printf '%s' "$APPLE_DEVELOPER_ID_P12_BASE64" | base64 -D > "$work/signing.p12"
security import "$work/signing.p12" -k "$keychain" -f pkcs12 \
  -P "$APPLE_DEVELOPER_ID_P12_PASSWORD" -T /usr/bin/codesign
rm "$work/signing.p12"
unset APPLE_DEVELOPER_ID_P12_BASE64 APPLE_DEVELOPER_ID_P12_PASSWORD
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$password" "$keychain" >/dev/null
unset password

if ! identity=$(security find-identity -v -p codesigning | awk '
  /"Developer ID Application: / { count++; id = $2 }
  END { if (count != 1 || length(id) != 40 || id !~ /^[[:xdigit:]]+$/) exit 1; print id }
'); then
  echo "::error::Expected exactly one valid Developer ID Application identity" >&2
  exit 1
fi
sign=(codesign --force --sign "$identity" --options runtime --timestamp)
"${sign[@]}" --identifier sh.roka.cli "$work/host/roka"
"${sign[@]}" --identifier sh.roka.vm --entitlements macos/entitlements.plist "$work/host/roka-vm"
security delete-keychain "$keychain"

for exe in roka roka-vm; do
  codesign --verify --strict "$work/host/$exe"
done
codesign --display --entitlements - "$work/host/roka-vm" | python3 -c '
import plistlib, sys
if plistlib.loads(sys.stdin.buffer.read()).get("com.apple.security.virtualization") is not True:
    sys.exit("Missing virtualization entitlement on roka-vm")
'

# The notary service accepts ZIP. Ship the same signed Mach-O files in tar.
(cd "$work/host" && zip -q -X "$work/host.zip" roka roka-vm)
printf '%s' "$APPLE_NOTARY_KEY_P8_BASE64" | base64 -D > "$work/AuthKey.p8"
unset APPLE_NOTARY_KEY_P8_BASE64
# Print the submission ID immediately so a slow review can be tracked even
# if the job times out. JSON output from submit --wait is buffered until exit.
notary=(--key "$work/AuthKey.p8" --key-id "$APPLE_NOTARY_KEY_ID" --issuer "$APPLE_NOTARY_ISSUER_ID")
submission=$(xcrun notarytool submit "$work/host.zip" "${notary[@]}" --output-format json |
  jq -sr 'select(length == 1) | .[0].id | strings')
: "${submission:?Apple returned no notarization submission ID}"
echo "Apple notarization submission $submission"
status=$(xcrun notarytool wait "$submission" "${notary[@]}" --timeout 30m --output-format json |
  jq -ser 'select(length == 1) | .[0].status')
echo "Notarization finished with status $status"
[[ "$status" == Accepted ]]

COPYFILE_DISABLE=1 tar -C "$work/host" -czf "$work/signed-host.tgz" roka roka-vm
mv "$work/signed-host.tgz" signed-host.tgz
