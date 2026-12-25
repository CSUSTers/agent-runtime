# 配置

`agent-runtime` 和 `agent-fetch-broker` 只从环境变量读取配置。下面的表列出全部变量。`tests/configuration_docs.rs` 用代码检查表里的名字、默认值和范围。

怎样把变量交给程序，见[部署](deployment.md)和 [fetch](fetch.md)。

## 规则

- 只在启动时读取，修改之后要重启。
- 标为“必填”的变量没有设置或者为空时，程序拒绝启动，并一次列出所有缺少的变量。
- 选填的变量不设置就使用默认值。设置成空字符串通常是错误，不等于没有设置，下面写明了的例外。
- 布尔值只能写 `true` 或 `false`。
- 数值是十进制整数，不带单位：256 MiB 写成 `268435456`。范围包括两端。写“≥ 1”的没有固定的最大值。
- 相对路径从进程的当前目录开始。建议都写绝对路径。
- 配置有错时，runtime 的退出码是 1，broker 是 69，原因在标准错误里。
- 设置了、但是没有起作用的 `AGENT_RUNTIME_*` 和 `AGENT_FETCH_*` 变量，启动时写进一条警告。原因可能是名字写错了，也可能是对应的功能没有打开。

## runtime

除了表里的变量，runtime 还用 `RUST_LOG` 设置日志级别，例如 `debug`，默认是 `info`。日志是 JSON，写到标准输出。

### 监听和鉴权

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_RUNTIME_TOKEN` | 必填 | 可见的 ASCII 字符 | 宿主程序的 token，可以访问所有工作区。至少有 32 字节时，才能用它签发 [namespace token](api.md#namespace-token)。更换它会让这些 token 全部失效 |
| `AGENT_RUNTIME_ADMIN_TOKEN` | 没有，空的也算没有 | 不能和 `AGENT_RUNTIME_TOKEN` 相同 | 打开 `/v1/workspaces/*`，见[管理工作区](api.md#管理工作区) |
| `AGENT_RUNTIME_ADDR` | `0.0.0.0:8080` | `IP:端口` | 监听地址。`agent-runtime healthcheck` 也用它 |
| `AGENT_RUNTIME_ALLOW_ROOT` | `false` | `true`、`false` | 允许用 root 运行。只用于在主机上没有 root 权限的 root，例如 rootless 容器 |
| `AGENT_RUNTIME_MAX_CONNECTIONS` | 1024，但不超过文件描述符软上限的一半 | 1–65536 | 同时打开的连接数，超出的连接等待 |
| `AGENT_RUNTIME_HEADER_TIMEOUT_SECS` | `120` | 1–3600 | 收完请求头的时间，也是空闲连接的保留时间 |
| `AGENT_RUNTIME_TRANSFER_IDLE_TIMEOUT_SECS` | `60` | 1–3600 | 接收请求体（上传和 JSON）或者发送响应，多久没有进展就中断 |
| `AGENT_RUNTIME_MAX_JSON_BODY_BYTES` | `2097152` | 1–67108864 | JSON 请求体的大小 |

### 工作区和文件

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_RUNTIME_WORKSPACE_ROOT` | `workspaces` | 路径 | 所有工作区的根目录，不存在时创建。路径里的软链接只在启动时解析。镜像里是 `/runtime/workspaces` |
| `AGENT_RUNTIME_WORKSPACE_MAX_BYTES` | 必填 | ≥ 1 | 所有工作区的配额。命令写的文件不受它限制，见[配额](api.md#配额) |
| `AGENT_RUNTIME_NAMESPACE_MAX_BYTES` | 和上一项相同 | 1 到上一项的值 | 一个工作区的配额。有多个 namespace 时应该设置，否则其中一个可以用完全部配额 |
| `AGENT_RUNTIME_WORKSPACE_TTL_SECS` | `0` | 0，或者 600–315360000 | 这么久没有使用的工作区会被删除。0 表示不删除 |
| `AGENT_RUNTIME_READ_BYTES_MAX_BYTES` | `268435456` | ≥ 1 | `/v1/read_bytes` 一次最多返回多少。请求里没有写 `max_bytes` 时，上限是 50 MiB |
| `AGENT_RUNTIME_MAX_OUTPUT_CHARS` | `12000` | 1–1048576 | 命令的输出、`/v1/read`、`/v1/grep` 和[给模型的工具](api.md#给模型的工具)最多返回多少字节。标准输出和标准错误分开计算 |
| `AGENT_RUNTIME_SKILLS_ROOT` | `skills` | 路径。空的表示不用 skills | skill 目录，见 [skills](api.md#skills)。不存在时没有 skill，日志里有一条警告。runtime 的用户不应该有写权限。镜像里是 `/runtime/skills` |

### 命令的沙箱

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_RUNTIME_BASH_ENABLED` | `true` | `true`、`false` | `false` 表示只用文件接口。这时不需要 cgroup 和 user namespace |
| `AGENT_RUNTIME_BASH_SANDBOX` | `namespace` | `namespace`、`auto`、`proot` | `auto` 在 namespace 不可用时退回隔离较弱的 proot，见[安全](security.md#两种沙箱) |
| `AGENT_RUNTIME_BASH_LANDLOCK` | `auto` | `auto`、`required`、`off` | `auto` 在内核支持时使用 Landlock。`required` 表示没有它就不提供 bash，不能和 `proot` 一起用 |
| `AGENT_RUNTIME_CONFIG_FILE` | 没有 | 绝对路径 | 以上两项也可以写在 JSON 文件里：`{"bash_sandbox":"namespace","bash_landlock":"auto"}`。环境变量优先 |
| `AGENT_RUNTIME_SANDBOX_READONLY_PATHS` | 空 | 逗号分隔的 `主机路径` 或 `主机路径:沙箱路径` | 命令能看到的更多目录和文件，见[添加只读目录](api.md#添加只读目录) |
| `AGENT_RUNTIME_EXEC_HELPER` | 和 `agent-runtime` 同一目录的 `agent-runtime-exec` | 带目录的路径 | 建立沙箱的辅助程序 |
| `AGENT_RUNTIME_BASH_RECOVERY_ATTEMPTS` | `6` | 0–100 | bash 在运行中出错之后尝试恢复几次。都失败时进程退出，由外部重启。0 表示不退出。启动以来还没有成功过时不计次数，一直重试，也不退出 |

### cgroup

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_RUNTIME_CGROUP_MODE` | `external` | `external`、`delegated` | `delegated`：runtime 自己划分启动时所在的 cgroup。compose 文件和 systemd 单元用它。`external`：使用下面两个预先建好的 cgroup |
| `AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT` | 用 `external` 时必填 | 绝对路径 | 装着 runtime 和所有命令的父 cgroup |
| `AGENT_RUNTIME_CGROUP_ROOT` | 用 `external` 时必填 | 绝对路径 | 用来建命令的 cgroup，必须是父 cgroup 的直接子目录 |
| `AGENT_RUNTIME_CGROUP_ALLOW_UNLIMITED_PARENT` | `false` | `true`、`false` | 允许父 cgroup 没有上限。这时命令合起来可以用完整台机器 |

### 一条命令的限制

父 cgroup 必须放得下一条命令和 runtime 自己，否则 bash 不可用，`/v1/status` 里有原因。怎样选择数值见[容量规划](deployment.md#容量规划)。

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_RUNTIME_COMMAND_TIMEOUT_SECS` | `120` | 1–86400 | `/v1/bash` 最长运行多少秒，请求里没有写时也用它。通过 [MCP](api.md#mcp) 最多 50 秒 |
| `AGENT_RUNTIME_MAX_CONCURRENT_COMMANDS` | 按父 cgroup 的进程数和内存计算 | 1–1024 | 同时运行的命令数，包括后台命令。大于 1 时，后台命令合计至少留出一个 |
| `AGENT_RUNTIME_MAX_COMMANDS_PER_NAMESPACE` | 没有，这时不限制 | 1–1024 | 一个 namespace 同时运行的命令数，包括后台命令。有多个 namespace 时应该设置，否则其中一个可以用完上一项 |
| `AGENT_RUNTIME_COMMAND_QUEUE_SECS` | `30` | 0–600 | 因为以上两项而排队时，一共最多等多少秒，之后返回 429 |
| `AGENT_RUNTIME_COMMAND_PIDS_MAX` | `64` | ≥ 1 | 进程和线程数 |
| `AGENT_RUNTIME_COMMAND_MEMORY_MAX_BYTES` | `268435456` | ≥ 1 | 内存，包括 `/dev/shm` |
| `AGENT_RUNTIME_COMMAND_MEMORY_SWAP_MAX_BYTES` | `0` | ≥ 0 | swap |
| `AGENT_RUNTIME_COMMAND_CPU_QUOTA_US` | `100000` | ≥ 1000 | 每个周期最多用多少微秒 CPU。`400000` 除以默认的周期就是 4 核 |
| `AGENT_RUNTIME_COMMAND_CPU_PERIOD_US` | `100000` | 1000–1000000 | 周期的长度，微秒 |
| `AGENT_RUNTIME_COMMAND_CPU_BUDGET_SECS` | 时限 × 配额 ÷ 周期 | ≥ 1 | 一条 `/v1/bash` 命令累计最多用多少秒 CPU |
| `AGENT_RUNTIME_COMMAND_NPROC` | 父 cgroup 的进程数减 32，不超过继承的硬上限 | ≥ 1 | `RLIMIT_NPROC`。它计算 runtime 用户的所有进程，不只是一条命令的 |
| `AGENT_RUNTIME_COMMAND_NOFILE` | `256` | ≥ 1，不超过继承的硬上限 | 每个进程打开的文件数 |
| `AGENT_RUNTIME_COMMAND_FSIZE_BYTES` | `67108864` | ≥ 1，不超过继承的硬上限 | 命令写出的单个文件的大小 |

### 后台命令

这些限制的作用见[后台命令](api.md#限制)。

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_RUNTIME_EXEC_TIMEOUT_SECS` | `3600` | 1–86400 | 最长运行多少秒，请求里没有写时也用它 |
| `AGENT_RUNTIME_EXEC_IDLE_SECS` | `600` | 0–86400 | 这么久没有人读输出或写输入，就终止它。0 表示不终止 |
| `AGENT_RUNTIME_EXEC_MAX_PER_NAMESPACE` | `2` | 1–1024 | 一个 namespace 同时运行的数量 |
| `AGENT_RUNTIME_EXEC_OUTPUT_BYTES` | `1048576` | 1–16777216 | 每条命令的输出缓冲区，在 runtime 的内存里 |
| `AGENT_RUNTIME_EXEC_RETENTION_SECS` | `300` | 1–86400 | 结束之后多久还能读输出 |
| `AGENT_RUNTIME_EXEC_MAX_ENDED` | `64` | 1–1024 | 最多保留多少条已经结束的命令 |

### trace

trace 是给运维看的操作记录：每个文件操作、命令和 reset，以及每次签发 namespace token，都有一行 JSON。命令的记录里有它用掉的 [CPU 时间和内存](api.md#命令怎样结束)。namespace、run_id 和命令编号只有散列值。客户端在收到响应之前断开时，文件操作没有记录，日志里也没有，但是可能已经完成。

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_RUNTIME_TRACE_JSONL` | `logs/runtime-traces.jsonl` | 路径。空的表示不记录 | 文件的位置。镜像里是 `/runtime/logs/runtime-traces.jsonl` |
| `AGENT_RUNTIME_TRACE_MAX_BYTES` | `52428800` | ≥ 0 | 文件达到这个大小时改名为 `.1`，再开始新的文件。不能改名时，例如 runtime 不能写它所在的目录，继续写原来的文件，日志里有一条警告。0 表示不轮转 |
| `AGENT_RUNTIME_TRACE_MAX_FILES` | `5` | 1–100 | 保留多少个旧文件 |

### fetch

`AGENT_RUNTIME_FETCH_ENABLED` 是 `false` 时，不读取这张表里的其他变量。

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_RUNTIME_FETCH_ENABLED` | `false` | `true`、`false` | 命令能不能用 `fetch`。需要 broker |
| `AGENT_FETCH_SOCKET` | 必填 | 绝对路径 | broker 的 Unix socket |
| `AGENT_FETCH_HMAC_KEY_FILE` | 必填 | 绝对路径，文件至少 32 字节 | 和 broker 共用的密钥 |
| `AGENT_FETCH_POLICY_VERSION` | 必填 | 非空 | 自己定的版本号，必须和 broker 的相同 |
| `AGENT_RUNTIME_FETCH_DEFAULT_POLICY` | `public` | 最多 64 个字母、数字、`-`、`_`、`.` | 请求和 [namespace token](api.md#namespace-token) 都没有写 `fetch_policy` 时用的策略。`none` 表示默认不能访问网络 |
| `AGENT_RUNTIME_REQUIRE_FETCH_FOR_READINESS` | `true` | `true`、`false` | broker 不可用时，`ok` 和 `/readyz` 是否算作没有就绪 |
| `AGENT_RUNTIME_FETCH_MAX_CONCURRENCY` | `2` | 1–16 | 一条命令同时进行的请求数，超出的排队 |
| `AGENT_RUNTIME_FETCH_MAX_REQUESTS` | `20` | 1–1000 | 一条命令的请求总数 |
| `AGENT_RUNTIME_FETCH_MAX_REQUEST_BYTES` | `8388608` | 1–268435456 | 请求正文的大小 |
| `AGENT_RUNTIME_FETCH_MAX_RESPONSE_BYTES` | `33554432` | 1–1073741824 | 解压之后的响应正文的大小 |

最后四个限制在 broker 里也有。两边不同时，较小的值生效。

## broker

### 必填

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_FETCH_SOCKET` | 必填 | 绝对路径 | broker 在这里创建 socket，权限 0660，属组是 `AGENT_FETCH_PEER_GID`。上级目录要先存在 |
| `AGENT_FETCH_PEER_UID` | 必填 | ≥ 1 | runtime 的 UID，镜像里是 10001。其他用户不能连接 |
| `AGENT_FETCH_PEER_GID` | 必填 | ≥ 1 | runtime 的 GID，镜像里是 10001。broker 的用户要属于这个组 |
| `AGENT_FETCH_HMAC_KEY_FILE` | 必填 | 绝对路径，文件至少 32 字节 | 和 runtime 相同的密钥 |
| `AGENT_FETCH_POLICY_VERSION` | 必填 | 非空 | 和 runtime 相同，也写进审计记录 |
| `AGENT_FETCH_DNS_SERVERS` | 必填 | 逗号分隔的 `IP:端口` | 只使用这些 DNS 服务器，不读 `/etc/resolv.conf` 和 `/etc/hosts` |
| `AGENT_FETCH_AUDIT_PATH` | 必填 | 绝对路径 | 审计文件。上级目录要先存在 |

### 策略和安全

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_FETCH_ENABLED` | `true` | `true`、`false` | `false` 时 broker 拒绝启动 |
| `AGENT_FETCH_POLICY_FILE` | 没有，这时只有 `public` | 绝对路径 | 命名的策略，见[策略](fetch.md#策略) |
| `AGENT_FETCH_DENY_CIDRS` | 空，启动时有一条警告 | 逗号分隔的网段 | 额外禁止的网段，通常是这个部署自己的公网地址。内网和保留网段总是禁止的 |
| `AGENT_FETCH_HMAC_PREVIOUS_KEY_FILE` | 没有，空的也算没有 | 绝对路径，文件至少 32 字节 | 更换密钥期间也接受的旧密钥，见[更换密钥](fetch.md#更换密钥) |
| `AGENT_FETCH_CREDENTIAL_HEADERS` | 空 | 逗号分隔的请求头名 | 也当作凭据处理的请求头。`Authorization`、`Cookie` 和常见的 API key 请求头已经包括在内 |
| `AGENT_FETCH_REDIRECT_KEEP_HEADERS` | 空 | 逗号分隔的请求头名，不能是凭据 | 重定向到别的站点时也保留的请求头 |
| `AGENT_FETCH_USER_AGENT` | `agent-runtime/<版本> (+https://github.com/CSUSTers/agent-runtime)` | 请求头的值，空的也算没有设置 | 命令没有指定时用的 `User-Agent` |

### 审计文件

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_FETCH_AUDIT_MAX_BYTES` | `0` | ≥ 0 | 达到这个大小时轮转，规则和 `AGENT_RUNTIME_TRACE_MAX_BYTES` 相同。0 表示不轮转，文件会一直变大 |
| `AGENT_FETCH_AUDIT_MAX_FILES` | `5` | 1–100 | 保留多少个旧文件 |

### 限制

| 变量 | 默认值 | 允许的值 | 含义 |
| --- | --- | --- | --- |
| `AGENT_FETCH_TOTAL_TIMEOUT_MS` | `30000` | 1–3600000 | 一次请求的总时间，包括重定向和传输。`fetch --timeout` 只能更短 |
| `AGENT_FETCH_DNS_TIMEOUT_MS` | `2000` | 1–10000 | 解析域名的总时间。最多尝试两次，每次最多用它的三分之一 |
| `AGENT_FETCH_CONNECT_TIMEOUT_MS` | `3000` | 1–30000 | 建立连接的时间，包括 TLS |
| `AGENT_FETCH_FIRST_BYTE_TIMEOUT_MS` | `5000` | 1–300000 | 请求发完之后，等响应头的时间 |
| `AGENT_FETCH_TUNNEL_IDLE_TIMEOUT_MS` | `30000` | 1–3600000 | 隧道多久没有数据就关闭 |
| `AGENT_FETCH_HANDSHAKE_TIMEOUT_MS` | `2000` | 1–30000 | 等 runtime 发来请求的时间 |
| `AGENT_FETCH_PRE_AUTH_CONNECTIONS` | `64` | 1–1024 | 处于上一项那个阶段的连接数 |
| `AGENT_FETCH_MAX_SESSIONS` | `256` | 1–4096 | 所有命令同时进行的请求数。它决定 broker 最多用多少内存，见[容量规划](deployment.md#容量规划)。示例的配置文件里是 18 |
| `AGENT_FETCH_MAX_REDIRECTS` | `5` | 1–20 | 一次请求最多跟随几次重定向 |
| `AGENT_FETCH_REQUEST_HEADER_MAX_BYTES` | `32768` | 1–32768 | 请求头的大小 |
| `AGENT_FETCH_RESPONSE_HEADER_MAX_BYTES` | `32768` | 1–32768 | 响应头的大小 |
| `AGENT_FETCH_RESPONSE_NETWORK_MAX_BYTES` | `16777216` | 1–1073741824 | 响应正文的大小，解压之前 |
| `AGENT_FETCH_MAX_CONCURRENCY` | `2` | 1–16 | 对应 `AGENT_RUNTIME_FETCH_MAX_CONCURRENCY` |
| `AGENT_FETCH_MAX_REQUESTS` | `20` | 1–1000 | 对应 `AGENT_RUNTIME_FETCH_MAX_REQUESTS` |
| `AGENT_FETCH_REQUEST_BODY_MAX_BYTES` | `8388608` | 1–268435456 | 对应 `AGENT_RUNTIME_FETCH_MAX_REQUEST_BYTES` |
| `AGENT_FETCH_RESPONSE_DECODED_MAX_BYTES` | `33554432` | 1–1073741824 | 对应 `AGENT_RUNTIME_FETCH_MAX_RESPONSE_BYTES` |

broker 没有日志级别，它的日志写到标准错误。

## 不需要设置的名字

- runtime 在沙箱里设置 `AGENT_FETCH_CONTROL_FD` 和 `AGENT_FETCH_REQUEST_BODY_MAX_BYTES`，给 `fetch` 命令使用。
- `AGENT_RUNTIME_TEST_*` 只用于测试，见 [README](../README.zh-CN.md#本地开发)。
- `DEPLOY_*` 只由 compose 文件读取，见[部署](deployment.md#compose-的变量)。
