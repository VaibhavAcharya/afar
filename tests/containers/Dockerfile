FROM rust:1-bookworm AS builder
WORKDIR /afar
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY tests/session.rs tests/session.rs
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/afar/target \
    cargo build --release && cp target/release/afar /usr/local/bin/afar

FROM builder AS tested
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/afar/target \
    cargo test --release

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        openssh-server openssh-client iproute2 procps python3 socat \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /run/sshd /etc/afar-test \
    && useradd --create-home --shell /bin/bash tester \
    && ssh-keygen -q -t ed25519 -N "" -f /etc/afar-test/id_ed25519 \
    && install -d -o tester -g tester -m 700 /home/tester/.ssh \
    && install -o tester -g tester -m 600 /etc/afar-test/id_ed25519.pub /home/tester/.ssh/authorized_keys \
    && printf 'Host *\n  IdentityFile /etc/afar-test/id_ed25519\n  StrictHostKeyChecking no\n  UserKnownHostsFile /dev/null\n  LogLevel ERROR\n' > /etc/ssh/ssh_config
COPY --from=builder /usr/local/bin/afar /usr/local/bin/afar
COPY tests/containers/scenarios.py /opt/afar-test/scenarios.py
