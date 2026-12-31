#!/bin/sh
# Install the latest Roka release for the current user.
set -eu

repo=tako-sh/roka
releases="https://github.com/$repo/releases/download"

err() {
    printf 'roka-install: %s\n' "$*" >&2
    exit 1
}

command -v curl >/dev/null 2>&1 || err "curl is required"
command -v tar >/dev/null 2>&1 || err "tar is required"

os=$(uname -s)
machine=$(uname -m)
case "$os:$machine" in
    Linux:x86_64) platform=linux; arch=amd64 ;;
    Linux:aarch64 | Linux:arm64) platform=linux; arch=arm64 ;;
    Darwin:arm64) platform=macos; arch=arm64 ;;
    Darwin:x86_64) err "Roka requires Apple Silicon on macOS" ;;
    *) err "unsupported platform: $os $machine" ;;
esac

# Release workflow replaces this with the release tag.
default_version=latest
tag=${ROKA_VERSION:-$default_version}
if [ "$tag" = latest ]; then
    tag=$(curl -fsSL "https://api.github.com/repos/$repo/releases/latest" |
        sed -n 's/^[[:space:]]*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' |
        head -n 1)
fi
[ -n "$tag" ] || err "could not determine the latest release"
case "$tag" in
    v*) ;;
    *) tag=v$tag ;;
esac

name="roka-$tag-$platform-$arch"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/roka-install.XXXXXX") ||
    err "could not create a temporary directory"
cleanup() {
    rm -rf "$tmp"
}
trap cleanup EXIT HUP INT TERM

printf 'Downloading Roka %s for %s/%s...\n' "$tag" "$platform" "$arch"
curl -fsSL "$releases/$tag/$name.tar.gz" -o "$tmp/$name.tar.gz"
curl -fsSL "$releases/$tag/$name.tar.gz.sha256" -o "$tmp/$name.tar.gz.sha256"

if command -v sha256sum >/dev/null 2>&1; then
    (cd "$tmp" && sha256sum -c "$name.tar.gz.sha256") >/dev/null
elif command -v shasum >/dev/null 2>&1; then
    (cd "$tmp" && shasum -a 256 -c "$name.tar.gz.sha256") >/dev/null
else
    err "sha256sum or shasum is required"
fi

tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
bundle="$tmp/$name"
[ -x "$bundle/roka" ] || err "unexpected archive layout"

bin="$HOME/.local/bin"

if [ "$platform" = linux ]; then
    "$bundle/roka" system install
else
    lib="$HOME/.local/lib/roka"
    stage="$lib/macos-stage.$$"
    old="$lib/macos-old.$$"
    mkdir -p "$lib" "$bin"
    rm -rf "$stage" "$old"
    cp -R "$bundle" "$stage"
    if [ -e "$lib/macos" ]; then
        mv "$lib/macos" "$old"
    fi
    if ! mv "$stage" "$lib/macos"; then
        if [ -e "$old" ]; then
            mv "$old" "$lib/macos"
        fi
        err "could not install Roka"
    fi
    rm -rf "$old"
    printf '#!/bin/sh\nexec "%s/macos/roka" "$@"\n' "$lib" >"$bin/roka.new.$$"
    chmod 755 "$bin/roka.new.$$"
    mv "$bin/roka.new.$$" "$bin/roka"
    printf 'Installed Roka %s\n' "$tag"
fi

case ":${PATH:-}:" in
    *":$bin:"*) ;;
    *)
        printf '\nAdd %s to your PATH:\n  export PATH="%s:$PATH"\n' "$bin" "$bin"
        ;;
esac
