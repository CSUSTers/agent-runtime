# agent-runtime

[中文](README.zh-CN.md)

A sandbox runtime for AI agents: one HTTP service that keeps a workspace for each user or task, reads and writes files in it, runs commands in a sandbox, and lets them reach the internet only through a proxy that you control.

- **Tools for models.** The runtime serves the names, descriptions and schemas of its tools and runs the calls. Two endpoints connect any model API, and one address connects every MCP client that can use HTTP.
- **Files.** Read, write, edit, search, list, move and delete, with quotas.
- **Commands.** Each command has its own sandbox and cgroup, with limits for time, CPU, memory and processes. Long ones run in the background and accept input.
- **Network.** Commands have no network. They can send HTTP requests with the program `fetch`. A separate program, the broker, checks every address, can restrict the sites, adds credentials that the command never sees, and writes an audit log.
- **Skills.** Instructions and scripts that every workspace can read.

It does not call models and does not keep conversations. That is the job of your program. [csust-got](https://github.com/CSUSTers/csust-got), a Telegram bot, is one that uses it.

## Try it

You need Linux 5.14 or newer with cgroup v2 on x86-64, and Docker 28 or newer. Nothing has to be cloned or built:

```bash
curl -fsSLO https://raw.githubusercontent.com/CSUSTers/agent-runtime/master/compose.trial.yml
export AGENT_RUNTIME_TOKEN=$(openssl rand -hex 32)
docker compose -f compose.trial.yml up -d --wait
```

If port 8080 is in use, run `export TRIAL_PORT=8081` first and use that port below, too.

Call two tools, as a model would:

```bash
call() { curl -s http://127.0.0.1:8080/v1/tools/call -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" -H 'Content-Type: application/json' -d "$1"; echo; }

call '{"namespace": "demo", "run_id": "1", "name": "write", "arguments": {"path": "a.txt", "content": "hello\n"}}'
call '{"namespace": "demo", "run_id": "1", "name": "bash", "arguments": {"command": "pwd; cat a.txt"}}'
```

The `text` of the second answer is `/workspace` and `hello`. `docker compose -f compose.trial.yml down --volumes` removes everything again.

This start is only for a first look, because its container has fewer protections. For real use, see [Deploy](#deploy).

## Connect an agent

**An MCP client** needs the address and two headers. The names of the file and its fields depend on the client:

```json
{
  "mcpServers": {
    "sandbox": {
      "type": "http",
      "url": "http://127.0.0.1:8080/mcp",
      "headers": {
        "Authorization": "Bearer <token>",
        "X-Runtime-Namespace": "demo"
      }
    }
  }
}
```

**A program of your own** passes the tools to the model and the calls to the runtime:

```python
tools = get("/v1/tools")["tools"]
...
for call in answer.tool_calls:
    result = post("/v1/tools/call", {
        "namespace": f"user-{user.id}",  # whose workspace it is; never chosen by the model
        "run_id": run_id,
        "name": call.name,
        "arguments": call.arguments,
    })
    messages.append(tool_result(call.id, result["text"]))
```

[examples/python/agent.py](examples/python/agent.py) and [examples/typescript/agent.ts](examples/typescript/agent.ts) are complete programs of about 80 lines. The [integration guide](docs/integration.md) goes through everything else that an integration has to decide: namespaces, timeouts, errors, files, network access, secrets and cleanup.

## Deploy

```bash
git clone https://github.com/CSUSTers/agent-runtime
cd agent-runtime
bash scripts/check-host.sh
cp deploy/runtime.env.example deploy/runtime.env
chmod 600 deploy/runtime.env
sed -i "s/^AGENT_RUNTIME_TOKEN=.*/AGENT_RUNTIME_TOKEN=$(openssl rand -hex 32)/" deploy/runtime.env
```

**On Ubuntu and Debian, load the AppArmor profile**, otherwise commands cannot run. Ubuntu 22.04 and Debian 12 have an AppArmor that is too old for it, see [deployment](docs/deployment.md#用-docker-compose-部署) (Chinese).

```bash
sudo install -m 0644 deploy/apparmor/agent-runtime /etc/apparmor.d/agent-runtime
sudo apparmor_parser -r /etc/apparmor.d/agent-runtime
echo 'DEPLOY_APPARMOR_PROFILE=agent-runtime' >> .env
```

Then start it:

```bash
docker compose up -d --build --wait
```

If a command returns `bash_unavailable`, the reason is in the status:

```bash
token=$(sed -n 's/^AGENT_RUNTIME_TOKEN=//p' deploy/runtime.env)
curl -s -H "Authorization: Bearer $token" http://127.0.0.1:8080/v1/status
```

`docker compose down` stops and removes the container, with `--volumes` also the workspaces.

### Programs in the image

Commands can use what is in the image: bash, coreutils, git, grep, jq, tar, unzip and so on. If you need Python, Node.js or a compiler, name the Debian packages when you build:

```bash
docker build --target runtime --build-arg EXTRA_PACKAGES="python3 nodejs" -t agent-runtime .
```

With compose, write `DEPLOY_EXTRA_PACKAGES=python3 nodejs` into `.env` and run `docker compose up -d --build --wait`. If you do not want to build, commands can also use [directories of the host](docs/api.md#添加只读目录). They are not in the `PATH` of the commands.

GitHub Actions publishes `ghcr.io/csusters/agent-runtime` and `ghcr.io/csusters/agent-fetch-broker` for x86-64. A release has the tags `<release-tag>` and `latest`, a branch has `<branch>` and `latest-<branch>`.

### From source

Without containers you need Rust 1.95 or newer, a C compiler and systemd. Ubuntu 24.04 and newer also have to allow user namespaces first, see [deployment with systemd](docs/deployment.md#用-systemd-部署). The systemd of your user creates a cgroup with limits, and the runtime divides it:

```bash
cargo build --locked --release --bins
systemd-run --user --unit=agent-runtime-demo --collect --working-directory="$PWD" \
  -p Delegate=yes -p KillMode=mixed -p MemoryMax=1G -p MemorySwapMax=0 -p TasksMax=512 -p CPUQuota=200% \
  --setenv=AGENT_RUNTIME_ADDR=127.0.0.1:8080 \
  --setenv=AGENT_RUNTIME_TOKEN=change-me \
  --setenv=AGENT_RUNTIME_WORKSPACE_ROOT="$PWD/demo/workspaces" \
  --setenv=AGENT_RUNTIME_WORKSPACE_MAX_BYTES=1073741824 \
  --setenv=AGENT_RUNTIME_TRACE_JSONL="$PWD/demo/logs/trace.jsonl" \
  --setenv=AGENT_RUNTIME_CGROUP_MODE=delegated \
  ./target/release/agent-runtime
```

`journalctl --user -u agent-runtime-demo` shows the log, `systemctl --user stop agent-runtime-demo` stops it.

If you only need the file endpoints, no cgroup is necessary:

```bash
AGENT_RUNTIME_ADDR=127.0.0.1:8080 AGENT_RUNTIME_TOKEN=change-me AGENT_RUNTIME_WORKSPACE_MAX_BYTES=1073741824 \
  AGENT_RUNTIME_WORKSPACE_ROOT="$PWD/demo/workspaces" AGENT_RUNTIME_BASH_ENABLED=false ./target/release/agent-runtime
```

## Documents

| Document | Language | Content |
| --- | --- | --- |
| [Integration guide](docs/integration.md) | English | How to connect an agent, step by step |
| [OpenAPI description](docs/openapi.yaml) | English | Every endpoint with its fields and limits |
| [HTTP interface](docs/api.md) | Chinese | Paths, error codes, background commands, skills, health checks and metrics |
| [Deployment](docs/deployment.md) | Chinese | Requirements, Docker Compose, systemd, capacity planning, backup, upgrades, troubleshooting |
| [Configuration](docs/configuration.md) | Chinese | All environment variables of the runtime and the broker |
| [fetch](docs/fetch.md) | Chinese | The broker, its policies, keys and audit log, and the program `fetch` |
| [Security](docs/security.md) | Chinese | Whom the runtime trusts, how the two sandboxes differ, accepted risks |
| [Changelog](CHANGELOG.md) | Chinese | Changes of each version and how to upgrade |

## Development

You need Linux and Rust 1.95 or newer:

```bash
sudo install -d -o "$USER" /workspace   # once: the tests need a writable /workspace
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --no-fail-fast
```

Tests whose requirements are missing are skipped and print the reason after `SKIP:`. CI sets these variables, so that they fail instead:

| Variable | Requires |
| --- | --- |
| `AGENT_RUNTIME_TEST_REQUIRE_PROOT` | `proot` is installed |
| `AGENT_RUNTIME_TEST_REQUIRE_NAMESPACE` | Ordinary users can create user namespaces |

`bash scripts/test-real-cgroup.sh` runs the tests that need a real cgroup (systemd and `jq`, no root). `bash scripts/test-compose.sh` starts everything with the compose files, checks commands, files, fetch, the audit log, a restart and the examples, and removes it again (Docker, `curl`, `jq`, Python and Node.js).

If you add or change an environment variable, change [docs/configuration.md](docs/configuration.md), too: a test compares it with the code. If you change the mounts or namespaces of the sandbox, change the seccomp and AppArmor rules in `deploy/`.

| Program | What it does |
| --- | --- |
| `agent-runtime` | The HTTP service |
| `agent-runtime-exec` | Puts a command into its cgroup, sets the limits, builds the sandbox and runs it |
| `fetch` | Used by commands: sends HTTP requests through the runtime |
| `agent-fetch-broker` | The separate proxy: checks addresses, applies policies, writes the audit log |
| `agent-runtime-net-probe` | For tests: checks that a command really cannot reach the network |

## License

[MIT](LICENSE)
