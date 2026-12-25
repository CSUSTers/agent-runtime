FROM rust:1.95-bookworm AS build

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src \
    && printf 'pub fn _dummy() {}\n' > src/lib.rs \
    && printf 'fn main() {}\n' > src/main.rs \
    && cargo build --locked --release --bins \
    && cargo clean --locked --release -p agent-runtime \
    && rm -rf src

COPY src ./src
RUN cargo build --locked --release --bins \
    && mkdir /audit

FROM debian:bookworm-slim AS runtime-base

LABEL org.opencontainers.image.source="https://github.com/CSUSTers/agent-runtime"

# More Debian packages for the commands, for example "python3 nodejs".
ARG EXTRA_PACKAGES=""
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        bash \
        ca-certificates \
        coreutils \
        file \
        findutils \
        git \
        grep \
        gzip \
        jq \
        less \
        procps \
        proot \
        sed \
        tar \
        unzip \
        $EXTRA_PACKAGES \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 runtime \
    && useradd --create-home --uid 10001 --gid 10001 runtime \
    && mkdir -p /runtime/workspaces /runtime/skills /runtime/logs \
    && chown runtime:runtime /runtime/workspaces /runtime/logs

WORKDIR /runtime
COPY --from=build /src/target/release/agent-runtime /usr/local/bin/agent-runtime
COPY --from=build /src/target/release/agent-runtime-exec /usr/local/bin/agent-runtime-exec
COPY --from=build /src/target/release/fetch /usr/local/bin/fetch
COPY --from=build /src/target/release/agent-runtime-net-probe /usr/local/bin/agent-runtime-net-probe

ENV AGENT_RUNTIME_ADDR=0.0.0.0:8080
ENV AGENT_RUNTIME_WORKSPACE_ROOT=/runtime/workspaces
ENV AGENT_RUNTIME_SKILLS_ROOT=/runtime/skills
ENV AGENT_RUNTIME_TRACE_JSONL=/runtime/logs/runtime-traces.jsonl

USER runtime
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s CMD ["agent-runtime", "healthcheck"]
CMD ["agent-runtime"]

FROM gcr.io/distroless/cc-debian12:nonroot AS broker

LABEL org.opencontainers.image.source="https://github.com/CSUSTers/agent-runtime"

COPY --from=build /src/target/release/agent-fetch-broker /usr/local/bin/agent-fetch-broker
# A new volume at this path gets the owner of the directory.
COPY --from=build --chown=10002:10001 --chmod=0700 /audit /var/log/agent-fetch

USER 10002:10001
ENTRYPOINT ["/usr/local/bin/agent-fetch-broker"]

FROM runtime-base AS runtime-security-test

LABEL org.csusters.agent-runtime.security-test-only="true"
USER root
RUN apt-get update \
    && apt-get install -y --no-install-recommends curl wget python3 nodejs \
    && rm -rf /var/lib/apt/lists/*
ENV AGENT_RUNTIME_SECURITY_TEST_ONLY=1
USER runtime

FROM runtime-base AS runtime
