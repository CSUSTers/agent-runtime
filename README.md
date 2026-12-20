# agent-runtime

Sandboxed Rust agent runtime and controlled fetch broker for [csust-got](https://github.com/CSUSTers/csust-got).

## Binaries

- `agent-runtime`: HTTP runtime service providing isolated workspace filesystem, trace, skills, and sandboxed Bash execution.
- `agent-runtime-exec`: Linux execution helper enforcing seccomp, cgroup, and rlimit boundaries.
- `fetch`: Sandboxed CLI client communicating with the runtime fetch proxy over an inherited Unix FD.
- `agent-runtime-net-probe`: Linux network/seccomp probe used for deployment verification.
- `agent-fetch-broker`: Isolated egress HTTP/HTTPS broker enforcing DNS, CIDR, redirect, budget, and audit controls.

## Development

Production builds target Linux (Rust 1.95+, edition 2024):

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --no-fail-fast
cargo build --locked --release --bins
```

## Container Images

```bash
docker build --target runtime -t agent-runtime .
docker build --target broker -t agent-fetch-broker .
```

GitHub Actions publishes `ghcr.io/csusters/agent-runtime:<tag>` and `ghcr.io/csusters/agent-fetch-broker:<tag>` on branch pushes (`<branch>` and `latest-<branch>`) and published releases (`<release-tag>` and `latest`).
