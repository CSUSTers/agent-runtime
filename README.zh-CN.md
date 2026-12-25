# agent-runtime

[English](README.md)

给 AI agent 使用的沙箱运行时：一个 HTTP 服务，为每个用户或任务保存一个工作区，在里面读写文件，在沙箱里执行命令，并且只让命令通过受控的代理访问外网。

- **给模型用的工具**：工具的名字、说明和参数由 runtime 提供，调用也由它执行。任何模型 API 都只需要两个接口，能用 HTTP 连接的 MCP 客户端只需要一个地址。
- **文件**：读、写、编辑、搜索、列目录、移动和删除，有配额。
- **命令**：每条命令有自己的沙箱和 cgroup，限制时间、CPU、内存和进程数。需要很久的命令可以在后台运行，并且能接收输入。
- **网络**：命令没有外网，只能用 `fetch` 发送 HTTP 请求。请求由单独的程序 broker 转发：它检查每个地址，可以限制站点，加上命令看不到的凭据，并记录审计。
- **skills**：给所有工作区提供只读的说明和脚本。

它不调用模型，也不保存对话，这些由你的程序负责。[csust-got](https://github.com/CSUSTers/csust-got)（一个 Telegram bot）是使用它的一个项目。

## 试用

需要 x86-64 的 Linux 5.14 或更新、cgroup v2 和 Docker 28 或更新。不用克隆，也不用构建：

```bash
curl -fsSLO https://raw.githubusercontent.com/CSUSTers/agent-runtime/master/compose.trial.yml
export AGENT_RUNTIME_TOKEN=$(openssl rand -hex 32)
docker compose -f compose.trial.yml up -d --wait
```

8080 端口被占用时，先执行 `export TRIAL_PORT=8081`，下面也用这个端口。

像模型那样调用两个工具：

```bash
call() { curl -s http://127.0.0.1:8080/v1/tools/call -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" -H 'Content-Type: application/json' -d "$1"; echo; }

call '{"namespace": "demo", "run_id": "1", "name": "write", "arguments": {"path": "a.txt", "content": "hello\n"}}'
call '{"namespace": "demo", "run_id": "1", "name": "bash", "arguments": {"command": "pwd; cat a.txt"}}'
```

第二个回答的 `text` 是 `/workspace` 和 `hello`。`docker compose -f compose.trial.yml down --volumes` 删除全部内容。

这种方式的容器少了一些保护，只适合试用。正式使用见[部署](#部署)。

## 接入 agent

**MCP 客户端**只需要地址和两个请求头。配置文件和字段的名字因客户端而异：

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

**自己的程序**把工具交给模型，再把模型的调用交给 runtime：

```python
tools = get("/v1/tools")["tools"]
...
for call in answer.tool_calls:
    result = post("/v1/tools/call", {
        "namespace": f"user-{user.id}",  # 决定用谁的工作区，不能由模型选择
        "run_id": run_id,
        "name": call.name,
        "arguments": call.arguments,
    })
    messages.append(tool_result(call.id, result["text"]))
```

[examples/python/agent.py](examples/python/agent.py) 和 [examples/typescript/agent.ts](examples/typescript/agent.ts) 是完整的程序，各约 80 行。接入时还要决定的事情，例如 namespace、超时、错误、文件、网络、密钥和清理，见[接入指南](docs/integration.md)（英文）。

## 部署

```bash
git clone https://github.com/CSUSTers/agent-runtime
cd agent-runtime
bash scripts/check-host.sh
cp deploy/runtime.env.example deploy/runtime.env
chmod 600 deploy/runtime.env
sed -i "s/^AGENT_RUNTIME_TOKEN=.*/AGENT_RUNTIME_TOKEN=$(openssl rand -hex 32)/" deploy/runtime.env
```

**Ubuntu 和 Debian 要加载 AppArmor 规则**，否则不能执行命令。Ubuntu 22.04 和 Debian 12 的 AppArmor 太旧，见[部署](docs/deployment.md#用-docker-compose-部署)。

```bash
sudo install -m 0644 deploy/apparmor/agent-runtime /etc/apparmor.d/agent-runtime
sudo apparmor_parser -r /etc/apparmor.d/agent-runtime
echo 'DEPLOY_APPARMOR_PROFILE=agent-runtime' >> .env
```

然后启动：

```bash
docker compose up -d --build --wait
```

命令返回 `bash_unavailable` 时，原因在状态里：

```bash
token=$(sed -n 's/^AGENT_RUNTIME_TOKEN=//p' deploy/runtime.env)
curl -s -H "Authorization: Bearer $token" http://127.0.0.1:8080/v1/status
```

`docker compose down` 停止并删除容器，加上 `--volumes` 时连工作区一起删除。

### 镜像里的程序

命令能用的就是镜像里的程序：bash、coreutils、git、grep、jq、tar、unzip 等。需要 Python、Node.js 或编译器时，在构建时选装 Debian 的软件包：

```bash
docker build --target runtime --build-arg EXTRA_PACKAGES="python3 nodejs" -t agent-runtime .
```

用 compose 时，在 `.env` 里写 `DEPLOY_EXTRA_PACKAGES=python3 nodejs`，再执行 `docker compose up -d --build --wait`。不想构建时，可以让命令使用[主机上的目录](docs/api.md#添加只读目录)，但是它不在命令的 `PATH` 里，要写完整的路径。

GitHub Actions 推送 `ghcr.io/csusters/agent-runtime` 和 `ghcr.io/csusters/agent-fetch-broker`，只有 x86-64。发布的版本有 `<release-tag>` 和 `latest` 两个标签，分支有 `<branch>` 和 `latest-<branch>`。

### 从源码运行

不用容器时，需要 Rust 1.95 或更新、C 编译器和 systemd。Ubuntu 24.04 及以后还要先允许创建 user namespace，见[用 systemd 部署](docs/deployment.md#用-systemd-部署)。让当前用户的 systemd 建一个有上限的 cgroup，runtime 自己划分它：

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

日志用 `journalctl --user -u agent-runtime-demo` 查看，停止用 `systemctl --user stop agent-runtime-demo`。

只用文件接口时，不需要 cgroup：

```bash
AGENT_RUNTIME_ADDR=127.0.0.1:8080 AGENT_RUNTIME_TOKEN=change-me AGENT_RUNTIME_WORKSPACE_MAX_BYTES=1073741824 \
  AGENT_RUNTIME_WORKSPACE_ROOT="$PWD/demo/workspaces" AGENT_RUNTIME_BASH_ENABLED=false ./target/release/agent-runtime
```

## 文档

| 文档 | 语言 | 内容 |
| --- | --- | --- |
| [接入指南](docs/integration.md) | 英文 | 一步一步接入 agent |
| [OpenAPI 描述](docs/openapi.yaml) | 英文 | 每个接口的字段和限制 |
| [HTTP 接口](docs/api.md) | 中文 | 路径规则、错误码、后台命令、skills、健康检查和指标 |
| [部署](docs/deployment.md) | 中文 | 主机的要求，Docker Compose、systemd 和其他环境，容量规划，备份，升级，排查 |
| [配置](docs/configuration.md) | 中文 | runtime 和 broker 的全部环境变量 |
| [fetch](docs/fetch.md) | 中文 | 部署 broker，策略，更换密钥，审计，`fetch` 命令的用法 |
| [安全](docs/security.md) | 中文 | 信任模型，两种沙箱的差别，接受的风险 |
| [变更记录](CHANGELOG.md) | 中文 | 每个版本的改动和升级步骤 |

## 本地开发

需要 Linux、Rust 1.95 或更新：

```bash
sudo install -d -o "$USER" /workspace   # 测试需要可写的 /workspace，只需执行一次
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --no-fail-fast
```

缺少依赖时，部分测试会跳过，并打印以 `SKIP:` 开头的原因。CI 设置下面的变量，让它们失败：

| 变量 | 要求 |
| --- | --- |
| `AGENT_RUNTIME_TEST_REQUIRE_PROOT` | 已安装 `proot` |
| `AGENT_RUNTIME_TEST_REQUIRE_NAMESPACE` | 允许普通用户创建 user namespace |

`bash scripts/test-real-cgroup.sh` 运行需要真实 cgroup 的测试（需要 systemd 和 `jq`，不需要 root）。`bash scripts/test-compose.sh` 用 compose 文件启动全部服务，检查命令、文件、fetch、审计、重启和示例，然后删除自己创建的内容（需要 Docker、`curl`、`jq`、Python 和 Node.js）。

新增或修改环境变量时，同时修改 [docs/configuration.md](docs/configuration.md)，测试会比较它和代码。修改沙箱的挂载或命名空间时，同时修改 `deploy/` 里的 seccomp 和 AppArmor 规则。

| 程序 | 作用 |
| --- | --- |
| `agent-runtime` | HTTP 服务 |
| `agent-runtime-exec` | 让命令加入 cgroup、设置限制、建立沙箱，再执行它 |
| `fetch` | 给命令用：通过 runtime 发送 HTTP 请求 |
| `agent-fetch-broker` | 单独的代理：检查地址、执行策略、写审计记录 |
| `agent-runtime-net-probe` | 给测试用：检查命令确实不能访问网络 |

## 许可证

[MIT](LICENSE)
