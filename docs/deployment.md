# 部署

全部变量见[配置](configuration.md)，隔离方式和接受的风险见[安全](security.md)，让命令访问外网见 [fetch](fetch.md)。

## 主机的要求

| 要求 | 原因 |
| --- | --- |
| Linux 5.14 或更新，x86_64 | 清理命令要用 `cgroup.kill`。aarch64 的代码存在，但是没有测试过 |
| 只用 cgroup v2，`stat -fc %T /sys/fs/cgroup` 输出 `cgroup2fs` | 限制每条命令的资源 |
| 普通用户可以创建 user namespace | 默认的沙箱用它隔离命令 |
| 用容器部署时，Docker 28 或更新，加上 compose 插件 | 容器要能写自己的 cgroup（`writable-cgroups`） |

`bash scripts/check-host.sh` 检查这些条件，只读取信息，不需要 root。用 systemd 部署时加上 `--systemd`，不检查 Docker。

只用文件接口时，这些要求都不需要：设置 `AGENT_RUNTIME_BASH_ENABLED=false`。

## 用 Docker Compose 部署

在仓库的根目录准备配置文件：

```bash
cp deploy/runtime.env.example deploy/runtime.env
chmod 600 deploy/runtime.env
sed -i "s/^AGENT_RUNTIME_TOKEN=.*/AGENT_RUNTIME_TOKEN=$(openssl rand -hex 32)/" deploy/runtime.env
```

**启用了 AppArmor 的主机要先加载规则。** Ubuntu 和 Debian 默认启用，`cat /sys/module/apparmor/parameters/enabled` 输出 `Y`。Docker 默认的规则禁止挂载，沙箱建不起来。

```bash
sudo install -m 0644 deploy/apparmor/agent-runtime /etc/apparmor.d/agent-runtime
sudo apparmor_parser -r /etc/apparmor.d/agent-runtime
echo 'DEPLOY_APPARMOR_PROFILE=agent-runtime' >> .env
```

规则需要 AppArmor 4（Ubuntu 24.04、Debian 13）。AppArmor 3 的主机（Debian 12、Ubuntu 22.04）不限制 user namespace，可以写 `DEPLOY_APPARMOR_PROFILE=unconfined`，这时容器没有 AppArmor 的保护，其他限制不变。

启动，再检查：

```bash
docker compose up -d --build --wait
token=$(sed -n 's/^AGENT_RUNTIME_TOKEN=//p' deploy/runtime.env)
curl -s -H "Authorization: Bearer $token" http://127.0.0.1:8080/v1/status
curl -s -H "Authorization: Bearer $token" -H 'Content-Type: application/json' \
  -d '{"namespace":"demo","run_id":"1","command":"pwd"}' http://127.0.0.1:8080/v1/bash
```

第一个响应里 `ok` 是 `true`，`bash_sandbox` 是 `namespace`。第二个响应里 `stdout` 是 `/workspace` 加一个换行。不是这样时，见[排查](#排查)。

compose 文件里写了 `restart: unless-stopped`，所以主机重启之后，runtime 跟着 Docker 服务启动，不用手工准备 cgroup。

### 容器的安全选项

`docker-compose.yml` 放开了四项 Docker 的默认限制，都是为了让 runtime 给命令建立更严格的沙箱：

| 选项 | 用途 | 放开了什么 |
| --- | --- | --- |
| `writable-cgroups=true` | 给每条命令建一个 cgroup | 容器只能改自己的 cgroup，不能超过容器的上限 |
| `seccomp:deploy/agent-runtime-seccomp.json` | 建立命名空间和挂载 | 比 Docker 默认的规则多允许 `unshare`（只允许一种参数）、`mount`、`mount_setattr`、`umount2` 和 `pivot_root` |
| `systempaths=unconfined` | 在沙箱里挂载新的 `/proc`。`/proc` 有一部分被遮盖时，内核不允许普通用户这样做 | 容器里能看到完整的 `/proc`。里面的敏感文件仍然只有 root 能读写，容器里的进程不是 root |
| `apparmor=agent-runtime` | 建立沙箱的挂载 | 只允许规则里列出的挂载 |

容器仍然没有任何 capability，以普通用户 10001 运行，根文件系统只读。`/tmp` 是一个 64 MiB 的 tmpfs，只有 proot 需要它。不需要 `privileged`。

镜像里的路径 `/runtime/workspaces` 和 `/runtime/skills` 也写在 AppArmor 规则里。使用 `AGENT_RUNTIME_SANDBOX_READONLY_PATHS` 时，把目录只读挂载到容器里，再在 AppArmor 规则里给每一项加一行。

### compose 的变量

这些变量只由 compose 文件读取，写在根目录的 `.env` 里，或者写在命令前面：

| 变量 | 默认值 | 含义 |
| --- | --- | --- |
| `DEPLOY_LISTEN` | `127.0.0.1:8080` | 主机上的地址和端口 |
| `DEPLOY_APPARMOR_PROFILE` | `docker-default` | AppArmor 规则的名字。主机没有启用 AppArmor 时不起作用 |
| `DEPLOY_RUNTIME_ENV` | `deploy/runtime.env` | runtime 的配置文件 |
| `DEPLOY_RUNTIME_IMAGE` | `agent-runtime` | 镜像。用发布的镜像时写 `ghcr.io/csusters/agent-runtime:<tag>`，启动时用 `--no-build` |
| `DEPLOY_EXTRA_PACKAGES` | 空 | 构建镜像时给命令多装的 Debian 软件包，用空格分开，例如 `python3 nodejs`。修改之后用 `--build` 重新构建 |
| `DEPLOY_MEMORY`、`DEPLOY_CPUS`、`DEPLOY_PIDS` | `1g`、`2`、`512` | runtime 和所有命令合计的上限，见[容量规划](#容量规划) |
| `DEPLOY_WORKSPACES`、`DEPLOY_LOGS` | 命名卷 `workspaces`、`logs` | 换成主机上的目录时写绝对路径，目录的属主必须是 10001:10001 |
| `DEPLOY_SKILLS` | `./skills` | skill 目录，只读 |
| `DEPLOY_BROKER_MEMORY` | `512m` | broker 的内存上限，要和 `AGENT_FETCH_MAX_SESSIONS` 一起改，见[容量规划](#容量规划) |
| `DEPLOY_BROKER_ENV`、`DEPLOY_BROKER_IMAGE`、`DEPLOY_FETCH_DIR`、`DEPLOY_FETCH_AUDIT`、`DEPLOY_FETCH_BRIDGE`、`DEPLOY_FETCH_POLICY_VERSION` | 见 [docker-compose.fetch.yml](../docker-compose.fetch.yml) | broker 的配置，见 [fetch](fetch.md) |

runtime 自己的变量都写在 `deploy/runtime.env` 里。

### 从另一个容器调用

runtime 使用普通 HTTP，默认只在主机的回环地址上监听。调用方也是容器时，让它加入 runtime 的网络，再访问 `http://agent-runtime:8080`：

```yaml
# 调用方的 compose 文件
services:
  my-app:
    networks: [default, agent-runtime]
networks:
  agent-runtime:
    name: agent-runtime_default
    external: true
```

这时可以在 `docker-compose.override.yml` 里去掉 runtime 的端口。需要从别的主机访问时，在前面加一个终止 TLS 的反向代理。

## 用 systemd 部署

需要 systemd 的 cgroup 委派和上面主机的要求，不需要 Docker。编译需要 Rust 1.95 或更新和 C 编译器。在仓库的根目录执行：

```bash
cargo build --locked --release --bins
sudo install -m 0755 target/release/{agent-runtime,agent-runtime-exec,fetch} /usr/local/bin/
sudo systemd-sysusers "$PWD/deploy/systemd/agent-runtime.sysusers"
sudo install -d -m 0755 /etc/agent-runtime /etc/agent-runtime/skills
sudo install -m 0600 deploy/runtime.env.example /etc/agent-runtime/runtime.env
sudo sed -i "s/^AGENT_RUNTIME_TOKEN=.*/AGENT_RUNTIME_TOKEN=$(openssl rand -hex 32)/" /etc/agent-runtime/runtime.env
sudo install -m 0644 deploy/systemd/agent-runtime.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now agent-runtime
```

启动之后的检查和 compose 部署相同，token 在 `/etc/agent-runtime/runtime.env` 里，只有 root 能读取。

- 命令能用的工具就是主机的 `/bin`、`/usr` 和 `/lib` 里的内容。
- 单元里的 `Delegate=yes` 把单元的 cgroup 交给 runtime。四个上限必须都设置。修改上限用 `sudo systemctl edit agent-runtime`。
- 不要再加会遮盖 `/proc`、限制命名空间或系统调用的选项，例如 `ProtectKernelTunables=`、`ProtectProc=`、`RestrictNamespaces=` 和 `SystemCallFilter=`，沙箱会建不起来。
- Ubuntu 24.04 及以后，启动之前还要允许建立沙箱的程序创建 user namespace。把下面的内容写进 `/etc/apparmor.d/agent-runtime-exec`，程序在别的位置时修改路径，再执行 `sudo apparmor_parser -r /etc/apparmor.d/agent-runtime-exec`：

  ```text
  abi <abi/4.0>,
  profile agent-runtime-exec /usr/local/bin/agent-runtime-exec flags=(unconfined) {
    userns,
  }
  ```

  也可以用 `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`，但是它放开整台主机。

不想安装时，可以用当前用户的 systemd 直接运行编译好的程序，见 [README](../README.zh-CN.md#从源码运行)。

## 其他环境

### 自己准备 cgroup

`AGENT_RUNTIME_CGROUP_MODE=external`（默认值）使用预先建好的 cgroup，适合较旧的 Docker，或者 runtime 不能改动自己的 cgroup 时：

- 父 cgroup（`AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT`）有 `pids.max`、`memory.max`、`memory.swap.max` 和 `cpu.max` 四个上限。
- 它下面有两个直接子目录：一个放 runtime 进程，另一个叫 `commands`（`AGENT_RUNTIME_CGROUP_ROOT`），用来建命令的 cgroup。
- 两级的 `cgroup.subtree_control` 都启用 `cpu`、`memory` 和 `pids`。
- runtime 的用户能在 `commands` 里建目录，能写父 cgroup 的 `cgroup.procs`。
- 用容器运行时，容器要使用主机的 cgroup 命名空间（compose 里写 `cgroup: host`），用 `cgroup_parent` 放在父 cgroup 下面，再把 `commands` 挂载到和主机相同的路径，并且可写。其他 cgroup 可以只读：对父 cgroup 的 `cgroup.procs`，内核只检查文件的权限，不检查挂载。[容器的安全选项](#容器的安全选项)里，除了 `writable-cgroups=true` 都仍然需要。

手工建的 cgroup 在主机重启之后消失，要在 runtime 启动之前重新建。两个 runtime 不能共用同一个 `commands`：启动和停止时都会清理里面的所有命令。

### Kubernetes

没有在 Kubernetes 上测试过。只用文件接口（`AGENT_RUNTIME_BASH_ENABLED=false`）时，它就是一个普通的单副本服务。执行命令还需要：

- 容器能写自己的 cgroup。Kubernetes 没有这个选项，要在节点的容器运行时里打开，例如 containerd 2.1 及以后的 `cgroup_writable`。
- `securityContext.seccompProfile` 用 `Localhost`，文件是 `deploy/agent-runtime-seccomp.json`。节点启用 AppArmor 时，还要加载并指定 `deploy/apparmor/agent-runtime`。
- `procMount: Unmasked`，它要求 Pod 设置 `hostUsers: false`。
- `resources.limits` 里有 `cpu` 和 `memory`，节点设置了 `podPidsLimit`。

其他注意事项：

- 设置 `enableServiceLinks: false`。否则名为 `agent-runtime` 的 Service 会给容器加上 `AGENT_RUNTIME_PORT` 之类的变量，启动时出现“没有作用的变量”警告。
- 只能有一个副本，更新策略用 `Recreate`，工作区放在 `ReadWriteOnce` 的卷上。
- 存活检查用 `/healthz`。`/readyz` 在 bash 不可用时返回 503，会让文件接口也收不到请求，见[健康检查](api.md#健康检查和指标)。
- ConfigMap 挂载出来的文件都是软链接，不能直接当作 skills 目录，要先复制成普通文件。

### Podman

没有测试过。

## 容量规划

容器或单元的上限由 runtime 和所有命令共用。runtime 为自己留出 32 个进程、64 MiB 内存，以及已经结束的后台命令的输出（`AGENT_RUNTIME_EXEC_MAX_ENDED` × `AGENT_RUNTIME_EXEC_OUTPUT_BYTES`，默认 64 MiB）。要让 N 条命令能同时用满自己的上限：

| 上限 | 至少 | 默认值，N = 3 |
| --- | --- | --- |
| 内存 | N × 每条命令的内存 + 64 MiB + 后台命令的输出 | 3 × 256 + 64 + 64 = 896 MiB，取 1 GiB |
| 进程 | N × 每条命令的进程数 + 32 | 3 × 64 + 32 = 224，取 512 |
| CPU | 每条命令的 CPU 配额。命令之间可以争用 | 1 核，取 2 核 |
| swap | 每条命令的 swap，默认是 0 | 0 |

- 没有设置 `AGENT_RUNTIME_MAX_CONCURRENT_COMMANDS` 时，runtime 按同样的公式算出 N。超出的命令最多排队 30 秒。
- 例如 4 条命令，每条 2 GiB 和 2 核：`AGENT_RUNTIME_COMMAND_MEMORY_MAX_BYTES=2147483648`、`AGENT_RUNTIME_COMMAND_CPU_QUOTA_US=200000`，再加上 `DEPLOY_MEMORY=9g` 和 `DEPLOY_CPUS=8`。
- 上限太小、放不下一条命令时，只有 bash 不可用，原因里写着需要多少。
- 命令实际用了多少 CPU 和内存，看 [trace](configuration.md#trace) 里的 `cpu_ms` 和 `memory_peak_bytes`，再决定每条命令的上限。
- N 大于 1 时，后台命令合计最多同时运行 N − 1 条，总有一个位置留给 `/v1/bash`。
- 多个用户共用一个 runtime 时，用 `AGENT_RUNTIME_MAX_COMMANDS_PER_NAMESPACE` 限制每个 namespace，否则一个用户可以占用所有 N 个位置。后台命令也算在内，所以 `AGENT_RUNTIME_EXEC_MAX_PER_NAMESPACE` 要更小，用户自己的后台命令才不会挡住他的其他命令。例如 N = 3 时，前者是 2，后者是 1。
- 允许 swap 时，runtime 的内存也可能被换到磁盘上，其中有 token 和签名密钥。磁盘没有加密时不要允许。
- 正在运行的后台命令的输出没有留出来。调大 `AGENT_RUNTIME_EXEC_OUTPUT_BYTES` 时，自己再加一些内存。
- 文件描述符的软上限决定连接数，compose 文件和单元里是 4096。
- broker 有自己的内存上限（`DEPLOY_BROKER_MEMORY`，或单元里的 `MemoryMax=`）。每个同时进行的请求最多用约 27 MiB：解压响应要 17 MiB，网站已经发来、命令还没有读取的数据要 6 MiB，网站还没有收下的上传要 4 MiB。broker 自己再用 20 MiB，所以默认的 512 MiB 够 `AGENT_FETCH_MAX_SESSIONS=18` 用，两个值要一起改。主机的 `net.core.rmem_max` 小于 1 MiB，而 `net.ipv4.tcp_rmem` 的第三个值大于 6 MiB 时，用这个值代替上面的 6 MiB。`net.ipv4.tcp_wmem` 的第三个值大于 4 MiB 时，用它代替上面的 4 MiB。

## 存储

| 目录 | 内容 | 丢失的后果 |
| --- | --- | --- |
| 工作区根目录 | 每个 namespace 一个工作区，以及 `.runtime-meta`（名字和使用时间）、`.runtime-jails`（正在运行的命令）、`.runtime-trash`（正在删除的内容） | 用户的文件没有了 |
| 日志目录 | trace，也就是操作记录 | 只影响查问题 |
| broker 的审计目录 | 每个 fetch 请求的记录 | broker 写不了审计时，拒绝所有请求 |

**给工作区一个大小固定的文件系统。** 配额只检查文件接口的写入，命令自己可以写满磁盘。独立的分区、逻辑卷或者有项目配额的目录都可以。它要比 `AGENT_RUNTIME_WORKSPACE_MAX_BYTES` 大一些，因为命令的 `/tmp` 也在里面，而且不计入配额。不这样做时，一条命令可能写满主机的磁盘，影响其他服务。

- compose 部署：用 `DEPLOY_WORKSPACES` 指向它。
- systemd 部署：把它挂载到 `/var/lib/agent-runtime/workspaces`，属主改成 `agent-runtime:agent-runtime`，不用修改单元。
- systemd 部署，放在别的路径：属主同样是 `agent-runtime:agent-runtime`，再用 `sudo systemctl edit agent-runtime` 加上下面的内容。单元里有 `ProtectSystem=strict`，没有列在 `ReadWritePaths=` 里的路径是只读的。

  ```ini
  [Service]
  Environment=AGENT_RUNTIME_WORKSPACE_ROOT=/srv/workspaces
  ReadWritePaths=/srv/workspaces
  ```

工作区根目录不能放在网络文件系统上，一个根目录只能给一个 runtime 用。

### 备份

停机备份最简单，得到的内容是一致的：

```bash
docker compose stop
docker run --rm --user 0:0 -v agent-runtime_workspaces:/workspaces:ro -v "$PWD:/backup" agent-runtime \
  tar -C /workspaces --exclude=./.runtime-jails --exclude=./.runtime-trash -czf /backup/workspaces.tar.gz .
docker compose start
```

恢复到空的卷，再启动 runtime：

```bash
docker compose stop
docker run --rm --user 0:0 -v agent-runtime_workspaces:/workspaces -v "$PWD:/backup:ro" agent-runtime \
  tar -C /workspaces -xpzf /backup/workspaces.tar.gz
docker compose start
```

- `.runtime-meta` 要一起备份，并保留修改时间，它就是工作区最后使用的时间。没有保留时，设置了 `AGENT_RUNTIME_WORKSPACE_TTL_SECS` 的部署会提前或推迟删除。
- 不停机时，用 `/v1/workspaces/export` 逐个导出，见[管理工作区](api.md#管理工作区)。没有导入接口。
- 还要备份配置文件、skills、fetch 的策略和密钥。它们里面有秘密，不要和工作区的备份放在一起。

## 日志和监控

- 日志是 JSON，写到标准输出，用 `docker compose logs` 或 `journalctl -u agent-runtime` 查看。
- 每个操作在 [trace](configuration.md#trace) 文件里有一行记录。文件默认轮转，最多占用约 300 MiB。
- 给指标 `agent_runtime_bash_ready` 为 0 和 `agent_runtime_trace_write_failures_total` 增加设置告警。全部指标见[健康检查和指标](api.md#健康检查和指标)。
- bash 在运行中出错而且不能恢复时，进程用退出码 1 结束，所以外部必须能重启它。compose 文件和单元都设置了自动重启。
- 启动时 bash 就不能用，进程不退出，而是一直重试，间隔最长 5 分钟。在主机上解决原因之后不用重启。
- 客户端提前断开的文件操作没有 trace，但是可能已经完成，见 [trace](configuration.md#trace)。

## 更换 token

`AGENT_RUNTIME_TOKEN` 和 `AGENT_RUNTIME_ADMIN_TOKEN` 都只有一个值，没有新旧并存的阶段：修改配置，重启 runtime，再更新调用方。中间的请求返回 401。用 compose 时，修改配置文件之后执行 `docker compose up -d`，`restart` 不会读取新的文件。

更换 `AGENT_RUNTIME_TOKEN` 之后，用旧值签发的 [namespace token](api.md#namespace-token) 全部失效，宿主程序要重新签发。

## 升级和回滚

1. 读[变更记录](../CHANGELOG.md)里两个版本之间的“升级”部分。
2. 备份工作区。
3. 更新仓库，对照 `deploy/*.env.example` 和两个 compose 文件的改动。安全规则和沙箱的代码要一起更新：先重新加载 AppArmor 规则，再换 runtime。
4. runtime 和 broker 用同一个版本，一起更新。不用镜像时，`agent-runtime`、`agent-runtime-exec` 和 `fetch` 也必须来自同一个版本。
5. 重新启动，再做一次[启动之后的检查](#用-docker-compose-部署)。

`docker compose up -d` 停止旧容器时，正在运行的命令会被取消，调用方收到已有的输出。后台命令不跨重启保留。

回滚就是换回旧版本的镜像或程序，以及旧的 AppArmor 规则。能不能直接使用现在的工作区，写在变更记录的“回滚”一节。

## 排查

原因在 `/v1/status` 的 `readiness_error` 里，日志里也有。runtime 会自己重试，所以解决原因之后最多等 5 分钟，或者重启它。修改了 runtime 的变量或者容器的选项时，一定要重新启动。

| 现象 | 处理 |
| --- | --- |
| 启动就退出，`required and missing or blank: ...` | 设置列出的变量 |
| 启动就退出，`must not run as root` | 用普通用户运行 |
| `NamespaceEnter: unshare: Operation not permitted` | 容器没有用 `deploy/agent-runtime-seccomp.json`，或者主机禁止 user namespace：检查 `sysctl user.max_user_namespaces kernel.unprivileged_userns_clone` |
| `NamespaceEnter: setgroups` 或 `uid_map`，或者 `MountRoot: ...: Permission denied` | AppArmor 拒绝了：加载规则，再设置 `DEPLOY_APPARMOR_PROFILE`。被拒绝的操作在 `sudo dmesg \| grep apparmor` 里 |
| `MountRoot: mount proc: Operation not permitted` | `/proc` 被遮盖：容器少了 `systempaths=unconfined`，或者单元里有 `ProtectKernelTunables=` 之类的选项 |
| `Read-only file system`，路径在 `/sys/fs/cgroup` 下 | 容器少了 `writable-cgroups=true`，或者 Docker 比 28 旧。[自己准备 cgroup](#自己准备-cgroup) 时，`commands` 没有挂载成可写 |
| `... must be distinct direct children of the approved aggregate parent` | runtime 和 `commands` 不在同一个父 cgroup 下面，见[自己准备 cgroup](#自己准备-cgroup)。容器常见的原因是没有使用主机的 cgroup 命名空间 |
| `Read-only file system`，路径在工作区根目录下 | 单元里少了 `ReadWritePaths=`，见[存储](#存储) |
| `... is max, but the parent cgroup must have a limit` | 设置缺少的上限 |
| `... but must be at least ...` | 调大容器的上限，或者调小命令的上限 |
| `proot error: can't create temporary file` 或 `can't write the loader` | proot 要在 `/tmp` 里创建并执行一个文件，所以 `/tmp` 必须可写、可执行。命令被强制结束时，这个 9 KB 的文件会留下来，`/tmp` 因此满了时，重启容器或服务 |
| `skills_skipped` 不为空 | 对应的 skill 有问题，见 [skills](api.md#skills) |
| `fetch broker unavailable: ...` | 见 [fetch 的排查](fetch.md#排查) |
| 工作区目录 `Permission denied` | 主机上的目录要属于 10001:10001 |
| 日志里有 `internal error` | runtime 或 broker 自己的代码出错（panic），这一条里有代码的位置。请把它报告给项目 |
