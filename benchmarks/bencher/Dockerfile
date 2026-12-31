FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd
ARG DEBIAN_FRONTEND=noninteractive
RUN apt-get update -qq && apt-get install -y --no-install-recommends \
    systemd-sysv dbus-user-session sudo uidmap slirp4netns iproute2 nftables iptables \
    bubblewrap skopeo libseccomp2 netavark aardvark-dns python3 busybox-static \
    docker.io docker-buildx podman passt crun curl procps ca-certificates dnsmasq-base kmod libpam-systemd \
    && rm -rf /var/lib/apt/lists/* \
    && usermod -aG docker ubuntu \
    && printf '%s\n' 'ubuntu ALL=(root) NOPASSWD: /usr/bin/python3 /bench/benchmarks/memory.py snapshot, /usr/bin/nsenter --target * --net *' >/etc/sudoers.d/ubuntu \
    && mkdir -p /etc/systemd/system/user@1000.service.d \
    && printf '[Service]\nDelegate=cpu memory pids cpuset\n' >/etc/systemd/system/user@1000.service.d/roka.conf \
    && truncate -s 0 /etc/machine-id
RUN chmod 0440 /etc/sudoers.d/ubuntu && visudo -c
COPY engine/roka engine/roka-run engine/roka-runtime /usr/local/bin/
COPY engine/systemd/*.service /etc/systemd/user/
COPY umoci /usr/local/libexec/roka/umoci
COPY probe /bench/fixture/probe
WORKDIR /bench
COPY benchmarks/ /bench/benchmarks/
COPY benchmarks/bencher/bench.service /etc/systemd/system/
ENTRYPOINT ["/bin/bash", "/bench/benchmarks/bencher/boot.sh"]
