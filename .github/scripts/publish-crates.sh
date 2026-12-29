#!/usr/bin/env bash
set -euo pipefail
shopt -s failglob

: "${CARGO_REGISTRY_TOKEN:?Missing CARGO_REGISTRY_TOKEN in the release environment}"
version=${GITHUB_REF_NAME#v}

# CI already compiled the packaged crates. Avoid running build scripts with a token.
cargo package --workspace --locked --no-verify
packages=()
for archive in target/package/*-"$version".crate; do
  file=${archive##*/}
  name=${file%-"$version".crate}
  # A previous attempt may have published only part of the workspace.
  status=$(curl -sS --retry 3 -A "Masu release (https://github.com/tako-sh/masu)" \
    -o target/registry-version.json -w '%{http_code}' \
    "https://crates.io/api/v1/crates/$name/$version")
  case "$status" in
    404) packages+=(-p "$name") ;;
    200)
      checksum=$(jq -er '.version | select(.yanked == false) | .checksum' target/registry-version.json)
      if [[ "$checksum" != "$(sha256sum "$archive" | cut -d' ' -f1)" ]]; then
        echo "::error::$name $version already exists with different contents"
        exit 1
      fi
      echo "$name $version already published and verified"
      ;;
    *) echo "::error::crates.io returned HTTP $status for $name"; exit 1 ;;
  esac
done

if (( ${#packages[@]} )); then
  cargo publish --locked --no-verify "${packages[@]}"
fi
