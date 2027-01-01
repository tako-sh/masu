#!/usr/bin/env bash
# Exercise an actual Docker save and an offline volume on a disposable runner.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
work=$(mktemp -d)
export DOCKER_CONFIG="$work/docker"
unset DOCKER_CONTEXT DOCKER_HOST
mkdir "$DOCKER_CONFIG" "$work/fixture"
docker context create source --docker host=unix:///var/run/docker.sock
engine=(docker --context source)
source_image=localhost/import-source:test
copy=localhost/import-copy:test
cp "$(command -v busybox)" "$work/fixture/busybox"
printf 'FROM scratch\nCOPY busybox /bin/tar\nCOPY busybox /bin/busybox\n' > "$work/fixture/Dockerfile"
roka build "$work/fixture" -t "$source_image" --docker-tar "$work/source.tar"
"${engine[@]}" load -i "$work/source.tar"
"${engine[@]}" volume create source_data
"${engine[@]}" run --rm --pull=never --network none -v source_data:/data "$source_image" /bin/busybox sh -ec 'echo migrated > /data/value'
roka import --context source image "$source_image" --tag "$copy"
roka import --context source volume source_data --helper-image "$source_image" --as transferred
test "$(roka run --rm -v transferred:/data:ro "$copy" /bin/busybox cat /data/value)" = migrated
test "$("${engine[@]}" run --rm --pull=never --network none -v source_data:/data:ro "$source_image" /bin/busybox cat /data/value)" = migrated
test "$(docker context show)" = default
roka volume rm transferred
roka image rm "$copy"
"${engine[@]}" volume rm source_data
"${engine[@]}" image rm "$source_image"
