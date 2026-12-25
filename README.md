# agent-runtime

面向 [csust-got](https://github.com/CSUSTers/csust-got) 的沙箱化 Rust Agent 运行时与受控 Fetch 出站代理。

## 组件说明

| 二进制 | 作用 |
| --- | --- |
| `agent-runtime` | HTTP 运行时服务，提供隔离工作区文件读写、技能快照、执行追踪与沙箱化 Bash 执行 |
| `agent-runtime-exec` | Linux 执行助手，负责 seccomp、cgroup v2 与 rlimit 资源边界隔离 |
| `fetch` | 运行在沙箱内的 CLI 客户端，通过继承的 Unix FD 经由运行时代理发起网络请求 |
| `agent-runtime-net-probe` | Linux 网络与 seccomp 探测工具，用于部署安全验证 |
| `agent-fetch-broker` | 独立的受控出站 HTTP/HTTPS 代理，统一执行 DNS、CIDR、重定向、流量预算与审计策略 |

## 文档

- [HTTP 接口](docs/api.md)：信任模型、鉴权、路径规则、错误码、健康检查和指标
- [OpenAPI 描述](docs/openapi.yaml)：每个接口的字段和限制

## 本地开发

执行 Bash 需要 Linux 5.14 或更新的内核（`cgroup.kill`）。

生产构建仅支持 Linux（Rust 1.95+，Edition 2024）：

```bash
sudo install -d -o "$USER" /workspace   # 测试需要可写的 /workspace，只需执行一次
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --no-fail-fast
cargo build --locked --release --bins
```

缺少依赖时，部分测试会跳过，并打印以 `SKIP:` 开头的原因。设置下面的环境变量后，跳过会变成失败，CI 就是这样运行的：

| 变量 | 要求 |
| --- | --- |
| `AGENT_RUNTIME_TEST_REQUIRE_PROOT` | 已安装 `proot` |
| `AGENT_RUNTIME_TEST_REQUIRE_NAMESPACE` | 允许普通用户创建 user namespace |

真实 cgroup v2 的测试默认标为 `ignored`，用脚本单独运行（需要 systemd 和 `jq`，不需要 root）：

```bash
bash scripts/test-real-cgroup.sh
```

## 容器构建与镜像发布

```bash
docker build --target runtime -t agent-runtime .
docker build --target broker -t agent-fetch-broker .
```

GitHub Actions 在代码检查通过后自动构建并推送以下镜像：

- `ghcr.io/csusters/agent-runtime:<tag>`
- `ghcr.io/csusters/agent-fetch-broker:<tag>`

分支推送发布 `<branch>` 与 `latest-<branch>` 标签；发布 GitHub Release 时发布对应 `<release-tag>` 与 `latest` 标签。

## 许可证

基于 [MIT License](LICENSE) 开源。
