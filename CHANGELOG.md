# 变更记录

## 未发布

从 0.2.1 升级之前，先看“升级”一节。很多默认行为有变化，调用方也需要修改。

### 新功能

- `/v1/tools` 和 `/v1/tools/call`：给模型用的工具，可以执行命令、读写和搜索文件。宿主程序只要在模型和 runtime 之间转发，不用自己写说明和参数格式，见[给模型的工具](docs/api.md#给模型的工具)。
- `/mcp`：支持 MCP（Model Context Protocol）的程序，例如用户电脑上的编辑器，不用写代码就能使用这些工具，见 [MCP](docs/api.md#mcp)。
- 后台命令 `/v1/exec`：读输出、写标准输入、终止和列表，见[后台命令](docs/api.md#后台命令)。
- 可以限制每个 namespace 同时运行的命令数。总共不止一个名额时，后台命令总是给短的命令留出一个。响应和 trace 里有每条命令用掉的 CPU 时间和内存，见[命令怎样结束](docs/api.md#命令怎样结束)。
- 文件接口 `/v1/list`、`/v1/stat`、`/v1/delete` 和 `/v1/move`。`/v1/read` 可以按行读取，`/v1/read_bytes` 可以读取一段，`/v1/edit` 可以替换一段文字，写入时可以用 `expected_sha256` 防止覆盖别人的修改。
- 用单独的 token 列出、删除和导出工作区。可以限制每个工作区的[大小](docs/api.md#配额)，所有工作区用同一个值。可以自动删除长时间没有使用的工作区。
- `/v1/tokens` 签发只能用于一个 namespace、会过期的 token，可以交给用户电脑上的程序，见 [namespace token](docs/api.md#namespace-token)。
- 命令可以使用回环网络、`/dev/shm`、会话和进程组。`env` 接受更多的变量名，例如 `PYTHONUNBUFFERED` 和 `NODE_OPTIONS`。运维可以添加只读目录。
- 以前只能调低的上限现在可以调高，只有 broker 的请求头和响应头仍然最多 32 KiB。runtime 可以自己划分 cgroup。可以关闭 bash，只用文件接口。
- fetch 的命名策略：限制站点、由 broker 加上凭据、访问指定的内网服务、`fetch proxy` 隧道，以及更换密钥时同时接受新旧两个密钥。
- broker 加上的凭据也可以来自请求的 `fetch_credentials`，例如用户自己的访问令牌，见[每个用户自己的凭据](docs/fetch.md#每个用户自己的凭据)。
- `/healthz`、`/readyz`、`/metrics` 和 `agent-runtime healthcheck`。trace 和审计可以轮转。
- bash 出错之后自动恢复。启动时就不能用的 bash 也会自动重试，解决原因之后不用重启。
- 部署用的 compose 文件、systemd 单元、安全规则和[文档](README.zh-CN.md#文档)。
- 构建镜像时可以选装 Debian 的软件包，例如 Python 和 Node.js，见[镜像里的程序](README.zh-CN.md#镜像里的程序)。默认什么都不加。
- `/v1/capabilities` 返回调用方需要知道的[限制和命令能用的程序](docs/api.md#查询限制和可用的程序)。每个错误用 `retryable` 说明原样重发有没有用。`bash_env_version` 可以不写。

### 升级

#### 部署

升级之前：

1. **确认 namespace 沙箱可用。** 默认的沙箱从 `auto` 改为 `namespace`。以前自动退回 proot 的部署，升级之后没有 bash，直到 namespace 沙箱可用，或者明确设置 `AGENT_RUNTIME_BASH_SANDBOX=auto`（或 `proot`）。旧版本的 `/v1/status` 里，`bash_sandbox` 是现在用的沙箱。主机要允许 user namespace，用 `bash scripts/check-host.sh` 检查。自己写的容器配置还要对照[容器的安全选项](docs/deployment.md#容器的安全选项)，例如 `systempaths=unconfined` 和 `apparmor=agent-runtime`，脚本检查不了这些。
2. **内核至少是 5.14。** 更旧的内核上 bash 不可用。容器有自己的 seccomp 规则时，要放行 `close_range` 和 `mount_setattr`：缺少前者时 bash 不可用，缺少后者时不能使用 namespace 沙箱。
3. **不要用 root 运行。** 用 root 启动会被拒绝。rootless 容器设置 `AGENT_RUNTIME_ALLOW_ROOT=true`。
4. **先更新 AppArmor 规则。** 沙箱的挂载有变化，使用旧规则时沙箱建不起来，见 [deploy/apparmor/agent-runtime](deploy/apparmor/agent-runtime)。seccomp 规则没有变。
5. **确认进程会被自动重启。** bash 在运行中出错、多次恢复失败之后，runtime 用退出码 1 结束。启动时 bash 就不能用时，进程不退出，一直重试。
6. **决定要不要保留旧的 trace。** trace 默认在 50 MiB 时轮转，保留 5 个旧文件，更早的记录会被删除。要像以前一样一直保留，设置 `AGENT_RUNTIME_TRACE_MAX_BYTES=0`。轮转需要在 trace 所在的目录里改名文件的权限，没有权限时继续写同一个文件，日志里有一条警告。broker 的审计文件也是这样。
7. **先更新读取 `/v1/skills` 的调用方**，它的 `schema_version` 变成了 2。

其他变化：

- **同时运行的命令有上限。** 默认按父 cgroup 计算，以前的上限（512 个进程、1 GiB）下是 3 条，超出的最多排队 30 秒。用 `AGENT_RUNTIME_MAX_CONCURRENT_COMMANDS` 和 `AGENT_RUNTIME_COMMAND_QUEUE_SECS` 修改。多个用户共用一个 runtime 时，还要设置 `AGENT_RUNTIME_MAX_COMMANDS_PER_NAMESPACE`，见[容量规划](docs/deployment.md#容量规划)。
- **`AGENT_RUNTIME_COMMAND_NPROC` 现在计算 runtime 用户的所有进程**，不只是一条命令的。同一个用户还运行别的程序时，需要调高。
- **父 cgroup** 不再要求四个固定的数值，但是必须有上限，而且放得下一条命令和 runtime 自己。
- **镜像里的 `/runtime` 和 `/runtime/skills` 属于 root**，以前属于 runtime 的用户。已有的命名卷和主机目录的属主不会改变。
- **使用 proot 的部署**：可以使用 proot 5.4，例如 Ubuntu 26.04 自带的，以前命令找不到 `/workspace`。proot 需要可写、可执行的 `/tmp`，自己写的部署里根文件系统只读时，要单独挂载一个。工作区和 skills 不要放在主机的 `/tmp` 下面。内核支持时，用 Landlock 限制命令能访问的目录，`/v1/status` 的 `bash_sandbox_landlock_abi` 说明有没有使用。内核早于 5.19 时，它还会让命令不能把文件改名或硬链接到另一个目录。`AGENT_RUNTIME_BASH_LANDLOCK=off` 可以关闭它，但是隔离会变弱。runtime 的用户能写 skills 目录时，启动时有一条警告，见 [proot 沙箱](docs/api.md#proot-沙箱)。
- **命令看到的 `/etc` 只有必要的文件。** 工具链需要自己的配置时，例如 `/etc/java-17-openjdk`，用 `AGENT_RUNTIME_SANDBOX_READONLY_PATHS` 添加。
- **skills**：有问题的 skill 被跳过，不再阻止启动。启动之后检查 `/v1/status` 的 `skills_skipped`。描述优先从 frontmatter 读取。目录不存在时也能启动，日志里有一条警告。根目录下的软链接不会被当成 skill，所以不能直接使用挂载出来的 ConfigMap。文件接口不能读取根目录下以点开头的文件，返回 403。运行时修改 skills 不再影响其他命令，正好在修改时启动的命令可能返回 503，重试即可。
- **工作区根目录**多了 `.runtime-meta` 和 `.runtime-trash`。启动时会删除上次残留的命令目录，以及名字是 `.<文件名>.agent-runtime-<16 位十六进制>.tmp` 的文件。备份时保留文件的修改时间。两个 runtime 不能共用一个根目录：后启动的会写一条警告，不清理残留，在先启动的结束之前也不删除过期的工作区。
- **工作区的大小**不计入 128 层目录以下的文件，这时日志里有一条警告。
- **连接**：默认最多 1024 个，请求头要在 120 秒内收完，请求行和请求头合计最多 96 KiB。传输 60 秒没有进展就中断，包括 JSON 请求体。
- **trace** 增加了 `code`（错误码）、`termination`（命令怎样结束）、`cpu_ms` 和 `memory_peak_bytes`（命令用掉的 CPU 时间和内存），以及 `command_id_hash`（后台命令编号的散列值）。`ok` 是 `false` 只表示 runtime 没有完成这个操作。命令超时以前是 `ok: false`、`error: "command timed out"` 和 `exit_code: null`，现在是 `ok: true`、`termination: "timeout"` 和 `exit_code: -1`。按 `ok` 告警的，要改成也看 `termination`。客户端断开之后，被取消的命令也有一条记录，`termination` 是 `canceled`。
- **日志**：程序自己出错（panic）时，runtime 有一条 `ERROR`，`message` 是 `internal error`；broker 有一行以 `agent-fetch-broker: internal error` 开头。日志写不出去时，例如磁盘满了，两个程序都继续工作，以前会退出或者中断当时的请求。
- 缺少的必填变量现在一次全部列出。没有起作用的变量会写进一条警告。空的 `AGENT_RUNTIME_TRACE_JSONL` 表示不记录 trace。
- `agent-runtime`、`agent-runtime-exec` 和 `fetch` 必须来自同一个版本，不能只换其中一个。
- `agent-runtime` 不接受不认识的命令行参数。
- 日志里的 `command_binding_owned_drain_complete` 只带 `command_cgroup`，不再有会话的计数。
- 不需要的 bash 可以关闭：`AGENT_RUNTIME_BASH_ENABLED=false`，这时不用再填写不存在的 cgroup。

用 fetch 的部署：

- runtime 和 broker 要一起升级。
- `AGENT_FETCH_MAX_DECOMPRESSION_RATIO` 不再使用，可以删除。
- `AGENT_FETCH_DENY_CIDRS` 和 `AGENT_FETCH_ENABLED` 现在是选填的。内网和保留网段总是禁止的，所以 `AGENT_FETCH_DENY_CIDRS` 只用来写这个部署自己的公网地址。
- 默认的 `User-Agent` 改成 `agent-runtime/<版本> (+https://github.com/CSUSTers/agent-runtime)`。对方按旧的值放行时，设置 `AGENT_FETCH_USER_AGENT`。
- 审计记录增加了字段，例如 `unix_time_ms`、`policy`、`connected_ip`、`final_origin` 和 `rejection_detail`，还多了 `outage` 记录。通过了鉴权但是被拒绝的请求现在也有记录。`request_body_bytes` 是实际发送的字节数。
- 审计记录里去掉了没有内容或者重复的字段：`start` 里的 `request_body_byte_len` 和 `request_body_sha256`，`completion` 里的 `request_body_byte_len`，以及 `quota` 里的 `request_bytes_used` 和 `response_bytes_used`（看 `request_body_bytes` 和 `decoded_bytes`）。网址不能解析时，`normalized_origin` 是 `null`，以前是 `invalid-origin`。
- `168.63.129.16` 属于 broker 总是拒绝的地址，见 [fetch](docs/fetch.md#防火墙)。用它当 DNS 服务器不受影响。
- broker 同时进行的请求有上限 `AGENT_FETCH_MAX_SESSIONS`，默认 256。每个请求最多用约 27 MiB 内存，所以它要和 broker 的内存上限相配，见[容量规划](docs/deployment.md#容量规划)。
- `AGENT_FETCH_DNS_TIMEOUT_MS` 仍然是解析域名的总时间，现在分给两次尝试，每次最多三分之一。DNS 服务器很慢时，把它调高。
- 命令结束或被取消时，它的请求马上结束，包括上传和隧道，审计里的 `cancellation_reason` 是 `client_disconnect` 或 `broken_pipe`。请求结束时，broker 直接断开和网站的连接：网站的日志里可能出现 connection reset，没有收完上传就返回响应的网站收不到剩下的内容。
- runtime 和 broker 的限制不同时，较小的值生效，不再让所有请求失败。

#### 调用方

- **先看 `termination`，不能只看状态码。** 命令启动之后，超时、内存不足和被取消都返回 200，并带上已有的输出。以前是 400。错误码见[命令怎样结束](docs/api.md#命令怎样结束)。
- **`/v1/bash` 的相对 `cwd` 改正了。** `sub` 现在是 `/workspace/sub`，和文件接口一样。以前相对路径用了两次，变成 `/workspace/sub/sub`。绕开了这个问题的调用方要改回来。
- **请求里不认识的字段会被拒绝**，返回 422 `invalid_body`，以前会被忽略。`/v1/write_bytes` 不认识的 `x-runtime-*` 请求头返回 400。先去掉请求里多余的字段，再升级。
- **客户端的超时要加上排队的时间**，默认是 30 秒。达到上限时返回 429 `too_many_commands`，可以稍后重试。
- **按 `code` 判断错误，不要按文字。** 除了 414、431，以及请求不符合 HTTP 格式时的 400，所有错误都是 JSON，有固定的 `code` 和 `retryable`，见[错误](docs/api.md#错误)。状态码有变化：
  - token 缺失或错误：401，以前是 403。
  - `/v1/bash` 的字段不合格：422，以前是 400。
  - `/v1/bash` 的 `Content-Type` 不对：415。请求体太大：413。以前都是 400。
  - `/v1/edit` 的补丁和文件对不上：409 `patch_conflict`，以前是 400。没有补丁：400，以前是 422。
  - 写入的目标是目录或管道，或者 `cwd` 是文件：400 `wrong_file_type`，以前是 403。
  - 没有权限：403 `permission_denied`。以前写入返回 400，搜索返回 500。
  - 配额不足：409 `quota_exceeded`。磁盘满：507 `disk_full`，启动命令时也一样。
  - 60 秒没有收到请求体的新数据：408 `body_timeout`，以前没有时限。
  - 请求行和请求头超过 96 KiB：431，没有 JSON 正文。
  - 文件已经写好，只是目录不能同步到磁盘：200，日志里有一条警告。以前是 500。
- **404 不再只表示接口不存在。** 后台命令不存在时也是 404。用 `code` 区分：`route_not_found` 和 `exec_not_found`。
- `timeout` 的写法不合格时返回 400，以前使用默认值。
- 命令的输出太长时，保留开头和结尾，以前只保留开头。
- `/v1/grep` 返回的 `output` 末尾可能有一行说明，过长的行只返回匹配附近的部分。
- `/v1/skills` 的 `schema_version` 是 2，`content` 包含 frontmatter。使用返回的 `description`，不要从 `content` 重新计算。
- 同一个文件正在被写入时，再写入或编辑返回 409 `destination_busy`。没有内容的补丁，或者有多余内容的补丁，返回 400 `invalid_patch`。
- 空文件的 `/v1/read_bytes` 返回 200。
- 另一次 reset 还在进行时，再次 reset 返回 409 `reset_in_progress`。有后台命令时返回 409 `namespace_active`，带上 `exec_ids`。
- 旧版本会忽略不认识的字段，例如 `start_line`、`timeout_ms`、`expected_sha256` 和 `fetch_policy`。新的调用方要先请求 `/v1/capabilities`，返回 404 就是旧版本。
- 严格解析 JSON 的客户端要允许新的字段。
- 命令里不能运行 x32 程序，这是 x86_64 上很少用的一种 32 位指针格式。在命令里设置 `SO_LINGER` 没有效果。

命令里的 `fetch`：

- 自定义的请求头不再跟着重定向到别的站点。
- 同时进行的请求超过上限时排队，以前直接失败。
- `--timeout` 可以超过 30 秒。broker 允许的时间更短时，错误里会说明。
- 能访问更多正常的网址和响应。响应头太大时，退出码是 65。gzip 内容后面有多余的数据时，是错误。
- 用 `--follow` 收到 300、304 或 305 时，原样返回这个响应，以前是错误。
- 管道里的下一个程序提前停止读取时，例如 `fetch … | head -n 1`，退出码总是 0。以前响应较短时是 70。
- `--output` 的路径里有反斜杠时，退出码是 65，错误里写明原因。
- 命令直接访问外部地址时，错误是 `Network is unreachable`，以前是 `Operation not permitted`。

#### 作为 Rust 库使用

库的接口没有稳定性承诺，这一版改动很多。主要的有：

- `AppState::auth_token` 换成 `AppState::auth`，类型是 `RuntimeAuth`。不需要鉴权时，必须写 `RuntimeAuth::Disabled`。`AppState` 还增加了很多字段。bash 可能在启动之后才准备好，用 `AppState::sandbox()` 和 `AppState::supervisor()` 读取现在使用的沙箱和 supervisor。
- `RuntimeConfig::cgroup` 是 `Option<CgroupMode>`，`cgroup_topology` 和 `rlimits` 换成 `command_limits` 等字段。`trace_jsonl_path` 是 `Option`。
- `CommandOutput` 用 `termination` 和丢掉的字节数代替 `exit_code` 和 `truncated`。`SupervisorError` 不再有 `TimedOut`、`Canceled` 和 `CpuBudgetExceeded`。
- `BashRequest` 增加了 `timeout_ms`、`fetch_policy` 和 `fetch_credentials`，`AuthMetadata` 增加了 `credentials`。`CommonRequest` 增加了 `unknown`，它的 `namespace` 是 `Option<String>`。
- `JsonlTraceSink::new` 需要轮转的参数。`BashHealth::unavailable` 需要公开和内部的两段说明。
- `FrozenSkillSnapshot::empty()` 直接返回值。
- `probe_sandbox` 不再需要 Landlock 的设置。`SandboxProbeResult` 去掉了 `landlock_ok`，看 `landlock_abi` 是不是 0。
- `OutputCommitGuard::commit_if_active` 成功时返回 `()`，`OutputCommitOutcome` 已经删除。`WorkspaceBudget` 不再检查上限是不是 0，也不检查根目录是不是绝对路径或软链接。
- `RuntimeFetchConfig::load_signing_key` 换成 `config::load_signing_key`。方法 `FetchBroker::serve_connection` 换成同名的函数，它多了参数 `closed`，这个 future 在对方关闭连接时结束。
- `TokenIssuer::issue` 不再返回 `Result`。
- `spawn_exec_helper` 是异步函数，和 `SpawnedExecHelper` 一样只在 Linux 上存在。`await_startup_status` 换成 `wait_for_startup`。`exec_from_config_fd` 没有参数和返回值，只在失败之后返回。传给 `install_exec_fds` 的描述符必须带 `FD_CLOEXEC`。
- `RuntimeFetchProxy::bind_command` 返回 `CommandLaunch`，`RuntimeFetchProxyError::category` 换成 `code`。`CommandBindingLease`、`LocalRequestState` 和 `LocalResponseState` 等类型已经删除。
- 删除了 `c7-test-support` 特性、没有人使用的函数和类型别名（例如 `new_command_id` 和 `Reservation`），以及 `EXIT_*` 等常量。

#### 回滚

换回 0.2.1 的程序和 AppArmor 规则。工作区可以直接使用。旧版本不使用 `.runtime-meta` 和 `.runtime-trash`，停机之后可以手动删除 `.runtime-trash`。0.2.1 不认识的变量不会报错，但是 `AGENT_RUNTIME_TRACE_JSONL` 不能为空，提高过的上限要改回去，cgroup 要按旧版本的要求准备。

用 fetch 时，0.2.1 的 broker 需要 `AGENT_FETCH_ENABLED=true` 和不为空的 `AGENT_FETCH_DENY_CIDRS`，它的限制不能比 runtime 的小。它不认识策略，`AGENT_FETCH_POLICY_FILE`、`AGENT_RUNTIME_FETCH_DEFAULT_POLICY` 和 `fetch_policy` 都不起作用，所以所有命令又能访问所有公网站点。

## 0.2.1 及更早

没有变更记录，见 [GitHub 的发布页面](https://github.com/CSUSTers/agent-runtime/releases)。
