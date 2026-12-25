# HTTP 接口

每个接口的字段、请求头、限制和可能的错误码见 [openapi.yaml](openapi.yaml)，可以用它生成客户端。这里写 OpenAPI 不方便表达的内容。

## 信任模型

- 一个 runtime 只服务一个可信的宿主程序，也就是持有 token、代替最终用户调用 runtime 的程序。拿到 token，就拿到了所有 namespace 的全部权限。
- namespace 用来隔开同一个宿主程序的不同用户或任务，不能当作不同宿主程序之间的权限边界。
- namespace 由宿主程序根据自己确认过的身份生成，不能直接采用最终用户或模型给出的值。
- 互不信任的宿主程序各运行一个 runtime，使用各自的 token、工作区根目录和 cgroup。工作区根目录和 cgroup 都不能共用：锁和配额只在进程内有效，启动时还会结束 cgroup 里残留的命令。
- skills 和 skill 的 `.env` 属于整个 runtime，不区分 namespace。
- 端口只对宿主程序开放。runtime 使用普通 HTTP，不提供 TLS。

## 鉴权

除了 `/healthz` 和 `/readyz`，所有接口都要带 `Authorization: Bearer <AGENT_RUNTIME_TOKEN>`。没有 token 或 token 错误时返回 401。

token 在读取请求体之前检查。这时 runtime 回答之后就关闭连接，不再接收剩下的请求体。请求体较大时，有的客户端看不到 401，只看到连接错误。

作为 Rust 库使用时，用 `AppState::auth` 选择鉴权方式。不需要鉴权时必须明确写 `RuntimeAuth::Disabled`。

## 例子

```bash
curl -s http://localhost:8080/v1/bash \
  -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"namespace": "user-1", "run_id": "run-1", "command": "echo hello > a.txt; ls", "timeout": "10s"}'
# {"bash_env_version":1,"termination":"exited","exit_code":0,"stdout":"a.txt\n","stderr":"","duration_ms":21,"timeout_ms":10000,"truncated":false,"stdout_dropped_bytes":0,"stderr_dropped_bytes":0}

curl -s http://localhost:8080/v1/read \
  -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"namespace": "user-1", "run_id": "run-1", "path": "a.txt"}'
# {"content":"hello\n","ok":true,"bytes":0,"truncated":false}

curl -s http://localhost:8080/v1/write_bytes \
  -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'x-runtime-namespace: user-1' -H 'x-runtime-run-id: run-1' -H 'x-runtime-path: data.bin' \
  --data-binary @data.bin
# {"ok":true,"path":"/workspace/data.bin","bytes_written":1024,"sha256":"…"}
```

## 路径

- 沙箱里和接口里的路径相同：工作区是 `/workspace`，skills 是 `/skills`。
- 相对路径从 `cwd` 开始，`cwd` 默认是 `/workspace`。`cwd` 自己是相对路径时，从 `/workspace` 开始。
- 不能使用 `..`，也不能经过软链接，即使目标在工作区里。
- `/skills` 只读，里面的 `.env` 不能读取。`read_bytes` 和 `write_bytes` 只能用于工作区。

## 错误

```json
{"error": "workspace capacity limit exceeded", "code": "quota_exceeded"}
```

程序只应该判断 `code`。`error` 是给人看的，以后可能改写。同一个 `code` 的状态码总是相同。4xx 由调用方解决，5xx 要由运维处理。

| `code` | 状态码 | 怎么处理 |
| --- | --- | --- |
| `unauthorized` | 401 | 检查 token |
| `unsupported_media_type`、`invalid_json`、`invalid_body`、`invalid_argument` | 415、400、422、400 | 修改请求。错误里有字段名，没有传入的值 |
| `body_too_large` | 413 | 大文件改用 `/v1/write_bytes`。已经在用它时，调高 `x-runtime-max-bytes` |
| `body_incomplete` | 400 | 重新发送 |
| `path_not_allowed` | 403 | 换一个路径 |
| `permission_denied` | 403 | 用命令修改文件或目录的权限 |
| `path_not_found`、`wrong_file_type`、`name_too_long` | 400 | 换一个路径 |
| `not_utf8` | 400 | 改用 `/v1/read_bytes` |
| `file_too_large` | 413 | 用命令分段处理 |
| `invalid_patch` | 400 | 重新生成补丁 |
| `patch_conflict` | 409 | 重新读文件，再生成补丁 |
| `invalid_pattern` | 400 | 简化正则表达式 |
| `destination_busy` | 409 | 稍后重试：另一个请求正在写同一个文件 |
| `namespace_active` | 409 | 等这个 namespace 的其他请求结束，再重试 |
| `quota_exceeded` | 409 | 清理工作区。所有 namespace 共用一份配额，占用空间的也可能是别人 |
| `quota_check_failed` | 500 | 通知运维 |
| `disk_full` | 507 | 通知运维 |
| `command_too_large` | 400 | 先把脚本写进文件，再执行它 |
| `too_many_commands` | 429 | 同时运行的命令已经到上限，排队也没有等到。命令没有运行，稍后重试 |
| `resources_exhausted` | 503 | 进程、内存或文件描述符暂时不够，命令没有运行。稍后重试 |
| `bash_disabled` | 501 | runtime 的配置关闭了 bash，不要重试。文件接口可用 |
| `bash_unavailable` | 503 | 等待恢复。文件接口仍然可用 |
| `skills_invalid` | 500 | 通知运维：skills 目录里有不合格的内容 |
| `runtime_env_*` | 400 | 修改 `env` 或 `skill_env` |
| `route_not_found`、`method_not_allowed` | 404、405 | 检查地址和 runtime 的版本。文件不存在时不会返回 404 |
| `internal` | 500 | 通知运维。原因在服务端日志里 |

返回给调用方的错误里没有宿主机上的路径。完整的原因写在服务端日志里。bash 不可用的原因还可以在 `/v1/status` 的 `readiness_error` 里看到。

## 命令怎样结束

命令只要启动了，`/v1/bash` 就返回 200，超时也一样。所以不能只看状态码，要看 `termination`。已经产生的输出总会返回。

| `termination` | 含义 | `exit_code` |
| --- | --- | --- |
| `exited` | 命令自己结束 | 真实的退出码 |
| `signal` | 主进程被信号杀死，例如段错误。编号在 `signal` 里 | -1 |
| `oom` | 内存超过了这条命令的上限，或者所有命令合计超过了父 cgroup 的上限 | -1 |
| `timeout` | 到了时限。实际采用的时限是 `timeout_ms` | -1 |
| `cpu_budget` | 累计的 CPU 时间用完 | -1 |
| `canceled` | 被 runtime 取消，例如 runtime 正在退出，或者 bash 变得不可用 | -1 |

以后可能增加新的值，遇到不认识的值时按失败处理。在 namespace 沙箱里，主进程是 1 号进程，内核忽略命令自己发给它、而它没有处理的信号：`kill $$` 没有作用，`abort()` 显示为 11 而不是 6。使用 proot 沙箱时，runtime 看不到命令收到的信号，`signal` 不可靠。

4xx 和 5xx 表示命令没有启动，或者 runtime 自己出错。

输出超过上限时保留开头和结尾，中间是一行 `[truncated: N bytes dropped]`，总长度不超过上限。`stdout_dropped_bytes` 和 `stderr_dropped_bytes` 是丢掉的字节数。

## 命令能用什么

默认的 namespace 沙箱里，每条命令有自己的网络、进程编号和挂载。

- **文件**：可以写 `/workspace`、`/tmp` 和 `/dev/shm`。后两个是空的，命令结束后删除。`/dev/shm` 最多 64 MiB，计入这条命令的内存上限。`HOME` 是 `/tmp`，需要保留缓存时在命令里改到 `/workspace` 下面。内核早于 5.19 而且启用了 Landlock 时，不能把文件改名或硬链接到另一个目录，错误是 `Invalid cross-device link`。`mv` 不受影响，它会改为复制。
- **系统目录**：`/bin`、`/usr`、`/lib`、`/lib64` 和 `/skills` 只读，可以执行。`/etc` 只有登录 shell、用户名、时区、动态库和证书需要的文件，没有 `shadow` 和私钥。
- **更多目录**：由运维用 `AGENT_RUNTIME_SANDBOX_READONLY_PATHS` 添加，见下文。
- **网络**：只有本机回环。同一条命令里可以启动服务，再通过 127.0.0.1、`::1` 或 Unix socket 访问它。宿主机、runtime 的端口和其他命令都连不上，访问外部地址会报 `Network is unreachable`。访问外网只能用 `fetch`。
- **Unix socket 文件**：留在工作区里的 socket 文件不会自动删除。再次监听同一个路径之前，要先删掉它，否则会报 `Address already in use`。
- **进程**：可以使用会话、进程组和作业控制。后台进程在命令结束时全部结束，包括用 `setsid` 启动的。
- **长度**：一条命令最长 131,071 字节，这是 Linux 对单个参数的限制。更长的脚本先用 `/v1/write` 写进工作区。

### 添加只读目录

`AGENT_RUNTIME_SANDBOX_READONLY_PATHS` 是用逗号分隔的列表，每一项是 `宿主机路径` 或 `宿主机路径:沙箱路径`，可以是目录，也可以是单个文件：

```bash
AGENT_RUNTIME_SANDBOX_READONLY_PATHS=/nix/store,/srv/toolchains:/opt/toolchains,/etc/java-17-openjdk
```

- 所有调用方都能读取，所以里面不能有密钥。
- 运行 runtime 的用户不能有写权限。
- 不要加入放着服务 socket 的目录：只读挂载挡不住连接 socket。
- 路径不存在，或者包含工作区、skills、trace、`fetch` 的密钥或 socket 时，runtime 拒绝启动。
- 软链接只在启动时解析一次，更新之后要重启 runtime 才会使用新版本。runtime 运行时不要删除或移走这些目录，旧版本等重启之后再删。否则 bash 会变成不可用，正在运行的命令都会被取消。

### proot 沙箱

proot 只用来兼容不能创建 user namespace 的系统，而且只适合互相信任的调用方。默认不使用，要用 `AGENT_RUNTIME_BASH_SANDBOX=proot`，或者 `auto`（namespace 不可用时退回 proot）明确选择。实际使用的沙箱在 `/v1/status` 的 `bash_sandbox` 里。它和 namespace 沙箱的区别：

- 命令和 runtime 共用网络、用户和进程编号。内核 6.12 以上时，命令不能向自己以外的进程发信号；更旧的内核上，或者设置了 `AGENT_RUNTIME_BASH_LANDLOCK=off` 时，一条命令可以结束别的调用方的命令，也可以结束 runtime。
- 不能创建网络 socket，不能使用会话和进程组，没有 `/dev/shm`。
- 5.2 以前的 proot 会等所有后台进程结束，返回的是最后结束的进程的退出码。例如 `sleep 1 & exit 3` 返回 0。Debian 12 和 13 自带的 5.1.0 就是这样。

## 容易忽略的行为
- 请求里不认识的字段会被忽略，不报错。
- `/v1/read` 和 `/v1/grep` 返回的 `bytes` 总是 0。
- 使用 `env` 或 `skill_env` 时，必须同时发送 `"bash_env_version": 1`。
- `/v1/grep` 的正则表达式有语法错误时，把它当作普通文字搜索。
- `timeout` 可以写整数秒，或者带单位 `ms`、`s`、`m`、`h` 的数，例如 `1.5s`、`1m30s`。也可以用整数字段 `timeout_ms`，两者只能写一个。超过上限的值按上限执行，其他写法返回 400。旧版本的 runtime 会忽略 `timeout_ms`。
- 同时运行的命令有上限，超出的先排队。排队的时间不计入命令的 `timeout`，客户端的超时要留出这段时间。
- bash 不可用之后，runtime 会定时自检，通过之后自动恢复。多次不通过时进程退出，由外部重启。`/v1/status` 的 `bash_failure` 和 `bash_failed_at` 说明原因的类别和时间。
- JSON 请求体的上限按 JSON 文本的长度计算。换行、引号和反斜杠编码之后各占两个字节。上限由 `AGENT_RUNTIME_MAX_JSON_BODY_BYTES` 设置，默认 2,097,152 字节。
- 写入失败时，之前创建的上级目录会留下来。

## 健康检查和指标

| 接口 | token | 含义 |
| --- | --- | --- |
| `GET /healthz` | 不需要 | 进程能够回应请求。bash 不可用时仍然是 200 |
| `GET /readyz` | 不需要 | 和 `/v1/status` 的 `ok` 相同，不满足时返回 503 |
| `GET /v1/status` | 需要 | 给运维看的完整状态，总是 200 |
| `GET /metrics` | 需要 | Prometheus 文本格式的指标 |

`/readyz` 返回 503 时，编排系统通常会停止转发所有请求，包括不需要 bash 的文件接口。工作区在 runtime 所在的机器上，换一个实例也读不到。所以只有一个实例，或者按 namespace 固定分配实例时，建议只用 `/healthz`，再给指标 `agent_runtime_bash_ready` 设置告警。

`agent-runtime healthcheck` 请求本机的 `/healthz`，用退出码表示结果，只需要 `AGENT_RUNTIME_ADDR`。镜像里的 `HEALTHCHECK` 使用它。

| 指标 | 含义 |
| --- | --- |
| `agent_runtime_bash_ready` | 0 表示 bash 不可用。配置关闭了 bash 时没有这个指标 |
| `agent_runtime_commands_active` | 正在运行或正在清理的命令数 |
| `agent_runtime_commands_total{result}` | 已经启动的命令怎样结束：`termination` 的值，或者 `error`（runtime 自己出错） |
| `agent_runtime_requests_total{op,code}` | 请求数。`op` 是接口名，不存在的地址是 `unknown`。`code` 是错误码，成功时是 `ok` |
| `agent_runtime_request_duration_seconds{op}` | 从收到请求到开始回答的时间 |
| `agent_runtime_workspace_bytes` | 工作区的用量。只在写文件时更新，启动后第一次写入之前没有这个指标 |
| `agent_runtime_workspace_limit_bytes` | 工作区的配额 |
| `agent_runtime_trace_write_failures_total` | 没有写进 trace 的记录数 |

broker 没有 HTTP 接口。它的计数器写进自己的日志：有变化时每分钟一行，退出时一行，以 `agent-fetch-broker: counters` 开头，后面是 JSON。
