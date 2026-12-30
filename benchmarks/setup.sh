#!/usr/bin/env bash
# For a fresh GitHub-hosted Ubuntu VM only.
set -euo pipefail
[[ $GITHUB_ACTIONS = true && $RUNNER_ENVIRONMENT = github-hosted ]]
runtime_only=false
if [[ ${1:-} == --runtime-only ]]; then runtime_only=true; fi
mkdir results
work=$(mktemp -d)
cd "$work"

apt=(sudo apt-get -o Acquire::Retries=3 -o Dir::Etc::sourcelist=/etc/apt/sources.list.d/ubuntu.sources -o Dir::Etc::sourceparts=-)
"${apt[@]}" update -qq
"${apt[@]}" install -y --no-install-recommends uidmap netavark aardvark-dns slirp4netns \
    iproute2 nftables bubblewrap skopeo dbus-user-session busybox-static

download() {
    local url="https://github.com/$1/releases/download/$2/$3"
    curl --retry 3 -fsSL "$url" -o "$3"
    echo "$4  $3" | sha256sum -c
}

case $(dpkg --print-architecture) in
    amd64) digest=b51c267ec394499e42c6fde47f240b7b7dba57ea49df0b5acd304378b82a3b71 ;;
    arm64) digest=5cfd17f2e7a4bcf9ed67ea1b955ca893d200349b9ce6a3d3707dba415f458a1f ;;
    *) echo "Unsupported runner architecture" >&2; exit 1 ;;
esac
umoci="umoci.linux.$(dpkg --print-architecture)"
download opencontainers/umoci v0.6.0 "$umoci" "$digest"
sudo install -Dm755 "$umoci" /usr/local/libexec/roka/umoci

if ! $runtime_only; then
    sudo install -m755 "$GITHUB_WORKSPACE"/engine/{roka,roka-runtime,roka-run} /usr/local/bin/
    download containerd/nerdctl v2.4.5 nerdctl-2.4.5-linux-amd64.tar.gz 95ca9df6e7f87f0ead6408a4394078bc15df10ac3c7dee694ff09fd36a8ea343
    tar xzf nerdctl-2.4.5-linux-amd64.tar.gz nerdctl
    sudo install -m755 nerdctl /usr/local/bin/
    download containernetworking/plugins v1.10.0 cni-plugins-linux-amd64-v1.10.0.tgz ce8603d6a1bd448efba5bd6dc44f38dce349f821aa57e1bb354b52628ebf1853
    sudo mkdir -p /opt/cni/bin
    sudo tar xzf cni-plugins-linux-amd64-v1.10.0.tgz -C /opt/cni/bin
fi

export XDG_RUNTIME_DIR="/run/user/$(id -u)"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
echo "XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR" >> "$GITHUB_ENV"
echo "DBUS_SESSION_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS" >> "$GITHUB_ENV"
sudo mkdir -p "/etc/systemd/system/user@$(id -u).service.d"
printf '[Service]\nDelegate=cpu memory pids cpuset\n' | sudo tee "/etc/systemd/system/user@$(id -u).service.d/roka.conf" --output-error=exit >/dev/null
sudo systemctl daemon-reload
sudo loginctl enable-linger "$USER"
sudo systemctl start "user@$(id -u).service"
units="$HOME/.config/systemd/user"
if ! $runtime_only; then
    mkdir -p "$units"
    install -m644 "$GITHUB_WORKSPACE"/systemd/*.service "$units/"
fi

# Ubuntu gates unprivileged user namespaces by executable path.
if [[ $(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null) == 1 ]]; then
    helpers=/usr/local/libexec/roka/userns
    sudo install -d -m750 -g "$(id -gn)" "$helpers"
    for binary in unshare bwrap; do
        sudo install -m750 -g "$(id -gn)" "/usr/bin/$binary" "$helpers/$binary"
        printf 'abi <abi/4.0>,\nprofile roka-%s %s/%s flags=(unconfined) { userns, }\n' \
            "$binary" "$helpers" "$binary" | sudo apparmor_parser -r
    done
    if ! $runtime_only; then
        sed -i "s|/usr/bin/unshare|$helpers/unshare|" "$units/roka-runtime-anchor.service"
    fi
    export PATH="$helpers:$PATH"
    echo "$helpers" >> "$GITHUB_PATH"
fi

if $runtime_only; then
    bash "$GITHUB_WORKSPACE/engine/systemd/install-network-helpers.sh"
    echo "$HOME/.local/bin" >> "$GITHUB_PATH"
    "$GITHUB_WORKSPACE/engine/roka" system install
    exit 0
fi

systemctl --user daemon-reload
if [[ -z ${MEMORY_ENGINE:-} || $MEMORY_ENGINE = roka ]]; then
    started=$(date +%s%N)
    systemctl --user start roka-runtime.service
    echo "$(( $(date +%s%N) - started ))" > "$GITHUB_WORKSPACE/results/service-start-ns"
    roka-runtime runtime-ctl check
fi
cd "$GITHUB_WORKSPACE"
{
    uname -srmo
    nproc
    grep -m1 'model name' /proc/cpuinfo
    roka --version
    podman --version
    if [[ -z ${MEMORY_ENGINE:-} || $MEMORY_ENGINE = podman ]]; then
        podman info --format '{{.Host.Security.Rootless}} {{.Host.OCIRuntime.Name}} {{.Host.NetworkBackend}} {{.Store.GraphDriverName}}'
    fi
    docker version --format '{{.Client.Version}} {{.Server.Version}}'
    docker info --format 'Docker storage {{.Driver}} {{json .SecurityOptions}}'
    docker buildx version
    containerd --version
    sudo nerdctl --version
    runc --version
    crun --version
} | tee results/versions.txt

mkdir fixture
gcc -Os -static -s -o fixture/probe benchmarks/probe.c
printf 'FROM scratch\nCOPY probe /probe\nCMD ["/probe"]\n' > fixture/Dockerfile
image=localhost/roka-probe:test
load=()
if [[ -z ${MEMORY_ENGINE:-} || $MEMORY_ENGINE = roka ]]; then
    load=(--load)
fi
roka build fixture -t "$image" --docker-tar "$work/probe.tar" "${load[@]}"
sha256sum "$work/probe.tar" fixture/probe | tee -a results/versions.txt
# A fresh, dedicated VM per engine for memory measurements. In particular,
# containerd runs without Docker on the nerdctl VM and is counted on both.
if [[ -n ${MEMORY_ENGINE:-} ]]; then
    sudo systemctl stop docker.socket docker.service containerd.service
    case "$MEMORY_ENGINE" in
        roka) ;;
        podman) podman load -i "$work/probe.tar" ;;
        docker)
            sudo systemctl start containerd.service docker.service
            docker load -i "$work/probe.tar"
            ;;
        nerdctl)
            sudo systemctl start containerd.service
            sudo nerdctl load -i "$work/probe.tar"
            ;;
        *) exit 1 ;;
    esac
    exit 0
fi
podman load -i "$work/probe.tar"
docker load -i "$work/probe.tar"
sudo nerdctl load -i "$work/probe.tar"
