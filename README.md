# agent-runtime

给 AI agent 使用的沙箱运行时：一个 HTTP 服务，为每个用户或任务保存一个工作区，在里面读写文件、执行命令，并通过受控的代理访问外网。[csust-got](https://github.com/CSUSTers/csust-got) 是使用它的一个项目。

- **文件**：读、写、编辑、搜索、列目录、移动和删除，有配额。
- **命令**：每条命令在自己的沙箱和 cgroup 里运行。支持长时间运行的后台命令和标准输入。
- **网络**：命令没有外网，只能用 `fetch` 发送 HTTP 请求。请求由单独的程序 broker 转发，它检查每个地址，可以限制站点、加上凭据并记录审计。
- **skills**：给所有工作区提供只读的说明和脚本。

## 快速开始

需要 Linux 5.14 或更新、cgroup v2 和 Docker 28 或更新，克隆之后可以用 `bash scripts/check-host.sh` 检查。

**Ubuntu 和 Debian 要在 `docker compose up` 之前加载 AppArmor 规则**，否则不能执行命令，见[部署](docs/deployment.md#用-docker-compose-部署)。

```bash
git clone https://github.com/CSUSTers/agent-runtime
cd agent-runtime
cp deploy/runtime.env.example deploy/runtime.env
chmod 600 deploy/runtime.env
sed -i "s/^AGENT_RUNTIME_TOKEN=.*/AGENT_RUNTIME_TOKEN=$(openssl rand -hex 32)/" deploy/runtime.env
docker compose up -d --build --wait
```

写一个文件，再用命令读出来：

```bash
token=$(sed -n 's/^AGENT_RUNTIME_TOKEN=//p' deploy/runtime.env)
api() { curl -s "http://127.0.0.1:8080$1" -H "Authorization: Bearer $token" -H 'Content-Type: application/json' -d "$2"; echo; }

api /v1/write '{"namespace": "demo", "run_id": "1", "path": "a.txt", "content": "hello\n"}'
api /v1/bash '{"namespace": "demo", "run_id": "1", "command": "pwd; cat a.txt"}'
```

第二条的 `stdout` 是 `/workspace\nhello\n`。返回 `bash_unavailable` 时，原因在 `/v1/status` 里：

```bash
curl -s -H "Authorization: Bearer $token" http://127.0.0.1:8080/v1/status
```

`docker compose down` 停止并删除容器，加上 `--volumes` 时连工作区一起删除。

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

只用文件接口时，不需要 cgroup，直接运行程序就可以：

```bash
AGENT_RUNTIME_ADDR=127.0.0.1:8080 AGENT_RUNTIME_TOKEN=change-me AGENT_RUNTIME_WORKSPACE_MAX_BYTES=1073741824 \
  AGENT_RUNTIME_WORKSPACE_ROOT="$PWD/demo/workspaces" AGENT_RUNTIME_BASH_ENABLED=false ./target/release/agent-runtime
```

## 文档

| 文档 | 内容 |
| --- | --- |
| [部署](docs/deployment.md) | 主机的要求，Docker Compose、systemd 和其他环境，容量规划，备份，升级，排查 |
| [配置](docs/configuration.md) | runtime 和 broker 的全部环境变量 |
| [fetch](docs/fetch.md) | 部署 broker，策略，更换密钥，审计，`fetch` 命令的用法 |
| [安全](docs/security.md) | 信任模型，两种沙箱的差别，接受的风险 |
| [HTTP 接口](docs/api.md) | 路径规则、错误码、后台命令、skills、健康检查和指标 |
| [OpenAPI 描述](docs/openapi.yaml) | 每个接口的字段和限制 |
| [变更记录](CHANGELOG.md) | 每个版本的改动和升级步骤 |

## 程序

| 程序 | 作用 |
| --- | --- |
| `agent-runtime` | HTTP 服务 |
| `agent-runtime-exec` | 为每条命令加入 cgroup、设置限制、建立沙箱，再执行它 |
| `fetch` | 沙箱里的命令，通过 runtime 发送网络请求 |
| `agent-fetch-broker` | 独立的出站代理，检查地址、执行策略、写审计记录 |
| `agent-runtime-net-probe` | 检查命令确实不能直接访问网络，用于测试 |

## 本地开发

需要 Linux、Rust 1.95 或更新：

```bash
sudo install -d -o "$USER" /workspace   # 测试需要可写的 /workspace，只需执行一次
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --no-fail-fast
```

缺少依赖时，部分测试会跳过，并打印以 `SKIP:` 开头的原因。设置下面的环境变量后，跳过会变成失败，CI 就是这样运行的：

| 变量 | 要求 |
| --- | --- |
| `AGENT_RUNTIME_TEST_REQUIRE_PROOT` | 已安装 `proot` |
| `AGENT_RUNTIME_TEST_REQUIRE_NAMESPACE` | 允许普通用户创建 user namespace |

真实 cgroup v2 的测试默认标为 `ignored`，用脚本单独运行（需要 systemd 和 `jq`，不需要 root）。上面的变量对它同样有效：

```bash
bash scripts/test-real-cgroup.sh
```

`bash scripts/test-compose.sh` 用两个 compose 文件启动整套服务，检查命令、文件、fetch、审计和重启，然后删除自己创建的内容（需要 Docker、`curl` 和 `jq`）。

新增或修改环境变量时，同时修改 [docs/configuration.md](docs/configuration.md)，测试会比较它和代码。修改沙箱的挂载或命名空间时，同时修改 `deploy/` 里的 seccomp 和 AppArmor 规则。

## 镜像

```bash
docker build --target runtime -t agent-runtime .
docker build --target broker -t agent-fetch-broker .
```

检查通过之后，GitHub Actions 推送两个 amd64 镜像：`ghcr.io/csusters/agent-runtime` 和 `ghcr.io/csusters/agent-fetch-broker`。发布的版本有 `<release-tag>` 和 `latest` 两个标签，分支有 `<branch>` 和 `latest-<branch>`。

命令能用的工具就是镜像里的程序：bash、coreutils、git、grep、jq、tar、unzip 等。需要 Python、Node.js 或编译器时，在这个镜像的基础上安装：

```dockerfile
FROM ghcr.io/csusters/agent-runtime:latest
USER root
RUN apt-get update && apt-get install -y --no-install-recommends python3 && rm -rf /var/lib/apt/lists/*
USER runtime
```

## 许可证

[MIT](LICENSE)
