# HTTP 接口

每个接口的字段、请求头、限制和可能的错误码见 [openapi.yaml](openapi.yaml)，可以用它生成客户端。这里写 OpenAPI 不方便表达的内容。变量的默认值和范围见[配置](configuration.md)。要让模型使用工作区，从[给模型的工具](#给模型的工具)开始。支持 MCP 的程序不用写代码，见 [MCP](#mcp)。

## 信任模型

- 一个 runtime 只服务一个可信的宿主程序，也就是持有 `AGENT_RUNTIME_TOKEN`、代替最终用户调用 runtime 的程序。拿到这个 token，就拿到了所有 namespace 的全部权限。
- 另一个程序只需要一个用户的工作区时，例如用户电脑上的编辑器，宿主程序给它一个 [namespace token](#namespace-token)。
- namespace 用来隔开同一个宿主程序的不同用户或任务，不能当作不同宿主程序之间的权限边界。
- namespace 由宿主程序根据自己确认过的身份生成，不能直接采用最终用户或模型给出的值。
- 互不信任的宿主程序各运行一个 runtime，使用各自的 token、工作区根目录和 cgroup。工作区根目录和 cgroup 都不能共用：锁和配额只在进程内有效，启动时还会结束 cgroup 里残留的命令。
- skills 和 skill 的 `.env` 属于整个 runtime，不区分 namespace。
- 端口只对宿主程序和拿到 namespace token 的程序开放。runtime 使用普通 HTTP，不提供 TLS。

## 鉴权

除了 `/healthz` 和 `/readyz`，所有接口都要带 `Authorization: Bearer <AGENT_RUNTIME_TOKEN>`。大部分接口也接受只能用于一个 namespace 的 [namespace token](#namespace-token)。没有 token，或者 token 错误、过期时返回 401。`/v1/workspaces/*` 使用另一个 token，见[管理工作区](#管理工作区)。

token 在读取请求体之前检查。这时 runtime 回答之后就关闭连接，不再接收剩下的请求体。请求体较大时，有的客户端看不到 401，只看到连接错误。

作为 Rust 库使用时，用 `AppState::auth` 选择鉴权方式。不需要鉴权时必须明确写 `RuntimeAuth::Disabled`。

### namespace token

namespace token 只能用于一个 namespace，而且会过期。宿主程序用 `AGENT_RUNTIME_TOKEN` 签发它，交给只应该访问一个工作区的程序。token 里的 `namespace` 和 `fetch_policy` 没有加密，这个程序可以读出来。

```bash
curl -s http://localhost:8080/v1/tokens \
  -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"namespace": "user-1", "expires_in_secs": 3600, "fetch_policy": "code-host"}'
# {"token":"eyJ…","expires_at":1761238167}
```

- **能做什么**：和 `AGENT_RUNTIME_TOKEN` 一样放在 `Authorization` 里，可以读写文件、执行命令、使用[给模型的工具](#给模型的工具)（也可以通过 [MCP](#mcp)）、reset 这个工作区，以及读取 `/v1/skills` 和 `/v1/capabilities`。用于 `/v1/status`、`/metrics` 和 `/v1/tokens` 时返回 403。
- **namespace**：请求里可以不写。写成别的 namespace 时返回 403。
- **访问外网**：所有命令使用签发时写的[策略](fetch.md#策略)，没有写时使用部署的默认策略。请求里的 `fetch_policy` 只能是同一个策略或者 `none`，否则返回 403。
- **skill 的 `.env`**：里面是运维的秘密，所以 `skill_env` 里有 `runtime-global` 时返回 403。
- **和宿主程序共用一个 namespace**：拿到 token 的程序可以修改工作区里的脚本，也可以使用宿主程序在这个 namespace 里启动的后台命令，包括写它的标准输入。所以宿主程序不要在这里运行带有秘密或者策略更宽的命令。
- **有效期**：`expires_in_secs` 最长是 31536000，也就是 365 天。runtime 不保存签发过的 token，不能单独作废其中一个。丢失时只能更换 `AGENT_RUNTIME_TOKEN`，这会让所有 namespace token 一起失效。所以有效期要短，到期之前再签发一个。到期时正在运行的命令不受影响，新的 token 可以继续使用它们。
- **签发的条件**：`AGENT_RUNTIME_TOKEN` 至少有 32 字节，否则返回 403。它太短时，拿到 namespace token 的人可以反复尝试，直到找出它。
- **和其他用户共用的资源**：同时运行的命令数，以及所有工作区合计的配额，所以应该设置 `AGENT_RUNTIME_MAX_COMMANDS_PER_NAMESPACE` 和 `AGENT_RUNTIME_NAMESPACE_MAX_BYTES`。已经结束的后台命令也是所有 namespace 合计[保留一定的数量](#限制)：一个程序连续启动很多条时，别人还没有读的输出会提前被删除。内存也是共用的：几百个大请求同时发来，或者每秒启动几十条很短的命令，都可能让 runtime 或者别人的命令因为内存不足被终止，所以前面的反向代理要限制每个客户端的连接数和请求频率。proot 沙箱里的命令可能影响别人的命令，所以用户互不信任时要用 namespace 沙箱，见 [proot 沙箱](#proot-沙箱)。

## 例子

读写文件和执行命令的请求都有这两个字段：

- `namespace` 决定使用哪个工作区。工作区不用事先创建，`/v1/reset` 删除它。使用 namespace token 时可以不写。
- `run_id` 是调用方自己定的标记，例如一次对话的编号，用来在日志和 [trace](configuration.md#trace) 里找到这些请求。那里只有散列值，用 `printf %s run-1 | sha256sum` 可以算出来。

```bash
curl -s http://localhost:8080/v1/bash \
  -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"namespace": "user-1", "run_id": "run-1", "command": "echo hello > a.txt; ls", "timeout": "10s"}'
# {"bash_env_version":1,"termination":"exited","exit_code":0,"stdout":"a.txt\n","stderr":"","duration_ms":21,"timeout_ms":10000,"truncated":false,"stdout_dropped_bytes":0,"stderr_dropped_bytes":0,"cpu_ms":13,"memory_peak_bytes":3870720,"fetch_policy":"none"}

curl -s http://localhost:8080/v1/read \
  -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"namespace": "user-1", "run_id": "run-1", "path": "a.txt"}'
# {"content":"hello\n","ok":true,"bytes":0,"truncated":false,"size":6}

curl -s http://localhost:8080/v1/write_bytes \
  -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'x-runtime-namespace: user-1' -H 'x-runtime-run-id: run-1' -H 'x-runtime-path: data.bin' \
  --data-binary @data.bin
# {"ok":true,"path":"/workspace/data.bin","bytes_written":1024,"sha256":"…"}
```

## 给模型的工具

很多模型接口支持工具：宿主程序把工具的名字、说明和参数格式发给模型，模型回答要调用哪个工具、参数是什么，宿主程序执行之后，把结果发给模型。runtime 提供现成的工具，宿主程序只要转发，用哪种模型接口都可以：

```text
tools = GET /v1/tools
模型每次调用工具时:
    r = POST /v1/tools/call {"namespace": "user-1", "run_id": "run-1", "name": call.name, "arguments": call.arguments}
    把 r.text 作为这次调用的结果发给模型
```

例如：

```bash
curl -s http://localhost:8080/v1/tools/call \
  -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"namespace": "user-1", "run_id": "run-1", "name": "bash", "arguments": {"command": "cat a.txt b.txt"}}'
# {"text":"hello\n[stderr]\ncat: b.txt: No such file or directory\n[exit code 1]","is_error":false,"result":{"termination":"exited","exit_code":1,…}}
```

| 工具 | 参数（`?` 表示可以不写） | 作用 |
| --- | --- | --- |
| `bash` | `command`、`cwd?`、`timeout_seconds?`、`background?` | 执行命令，使用 `/v1/bash`。`background` 是 `true` 时使用 `/v1/exec`，命令在[后台](#后台命令)运行 |
| `bash_output` | `exec_id`、`wait_seconds?` | 返回后台命令的新输出，以及它是否还在运行。runtime 记住上次读到哪里，和 `/v1/exec/output` 的 `cursor` 无关。没有收到的回答不会再返回一次，里面的输出可以从 `/v1/exec/output` 读取 |
| `bash_stop` | `exec_id` | 终止后台命令，使用 `/v1/exec/stop` |
| `read` | `path`、`start_line?`、`max_lines?` | 读文本文件，使用 `/v1/read` |
| `write` | `path`、`content` | 写文本文件，使用 `/v1/write` |
| `edit` | `path`、`old_string`、`new_string`、`replace_all?` | 替换文件里的一段文字，使用 `/v1/edit` |
| `list` | `path?`、`recursive?` | 列出目录，不包括 `.git`，使用 `/v1/list` |
| `grep` | `pattern`、`path?` | 搜索文件，不包括 `.git`，使用 `/v1/grep` |

关闭了 bash 时，没有前三个工具。

- **读取列表**：每次对话开始时读取一次，不要写死在程序里。工具的说明里有这个部署的时限、能用的程序和 [skills](#skills)，也会随版本改进。部署不变时，内容和顺序都不变，模型接口可以一直使用缓存的提示词。只有 `bash` 的说明，在 bash 第一次可用时可能改变：那时才知道有哪些程序，以及用哪种沙箱。
- **参数格式** `input_schema` 是 JSON Schema。有的模型接口把这个字段叫做 `parameters`。
- **`arguments`** 原样使用模型给出的内容。可以是对象，也可以是包含这个对象的字符串，因为有的模型接口给出字符串。
- **由宿主程序决定的内容**：`env`、`skill_env`、`fetch_policy` 和 `fetch_credentials` 的含义和 `/v1/bash` 相同，只有 `bash` 使用它们。它们和 `namespace` 都不在参数格式里，模型写进 `arguments` 时会被拒绝。
- **访问外网**：调用时写了 `fetch_policy`，读取列表时也要写同一个值，例如 `/v1/tools?fetch_policy=none`。这样 `bash` 的说明才和实际一致。
- **`cwd`**：请求里的 `cwd` 是相对路径的起点，也是命令开始的目录。工具的说明里写的总是默认的 `/workspace`，所以使用别的目录时，要在提示词里告诉模型。
- **模型的错误**：例如参数不对，或者文件不存在。模型看到原因就能改正，所以状态码是 200，`is_error` 是 `true`，`code` 是[错误码](#错误)，`text` 是原因，同样发给模型。命令只要运行过，`is_error` 就是 `false`，不管退出码是多少。
- **其他错误**由宿主程序处理，和其他接口一样返回 4xx 或 5xx，见[错误](#错误)。
- **`result`** 是所用接口的完整回答，给宿主程序用，例如退出码和用掉的 CPU 时间。程序不要分析 `text`，它的文字可能改写。
- **HTTP 超时**和没有写时限的 `/v1/bash` [一样计算](#查询限制和可用的程序)，而且要超过 30 秒：`bash_output` 最多等这么久。

## MCP

[MCP](https://modelcontextprotocol.io)（Model Context Protocol）是智能体程序查找和调用工具的协议，很多编辑器和聊天程序都支持它。这样的程序不用写代码就能使用[给模型的工具](#给模型的工具)，只要在它的配置里写上 `/mcp` 的地址和请求头。例如下面的 `.mcp.json`，文件名和字段名因程序而异：

```json
{
  "mcpServers": {
    "runtime": {
      "type": "http",
      "url": "https://runtime.example/mcp",
      "headers": {"Authorization": "Bearer eyJ…"}
    }
  }
}
```

用户电脑上的程序要用 [namespace token](#namespace-token)。不要把 `AGENT_RUNTIME_TOKEN` 写进这样的配置，它能访问所有工作区。runtime 不提供 TLS，所以从别的主机连接时，前面要有反向代理。

| 请求头 | 含义 |
| --- | --- |
| `X-Runtime-Namespace` | 使用哪个工作区。用 `AGENT_RUNTIME_TOKEN` 时必须写，没有默认值。用 namespace token 时可以不写 |
| `X-Runtime-Run-Id` | 和其他接口的 `run_id` 相同。不写时是 `mcp` |
| `X-Runtime-Fetch-Policy` | 和其他接口的 [`fetch_policy`](#命令访问外网) 相同 |

runtime 因为这些请求头拒绝请求时，状态码仍然是 200，原因在回答的 `error.message` 里，因为有的客户端不显示其他状态码的内容。token 错误时返回 401，token 不允许这个 namespace 时返回 403，和其他接口一样。token 不允许这个策略时，读取工具列表返回 403，调用 `bash` 得到工具的错误。

- **时限**：`bash` 最多运行 50 秒，部署的时限更短时按部署的时限，因为很多客户端等 60 秒就放弃。更长的任务用 `background`。命令排队的时间不算在内，所以客户端和反向代理的超时最好是 50 秒加上 `commands.queue_ms`，再加几秒，见[查询限制](#查询限制和可用的程序)。
- **断开连接**时，正在运行的命令被取消，后台命令继续运行。用 2025-11-25 和更早的协议版本时，有的客户端取消调用却不断开连接，只发送通知 `notifications/cancelled`。runtime 忽略这个通知，命令继续运行，直到结束或者达到时限。
- **工具的错误**都是给模型的结果，`isError` 是 `true`。`/v1/tools/call` 用 4xx 和 5xx 返回的错误也是这样，因为这里没有能处理它们的宿主程序。
- **不能使用** `env`、`skill_env`、`fetch_credentials` 和请求的 `cwd`。需要它们的宿主程序使用 `/v1/tools/call`。
- **协议版本**是 2026-07-28、2025-11-25、2025-06-18 和 2025-03-26。只有工具，没有 MCP 的其他功能。每个请求得到一个 JSON 回答，没有会话，也没有事件流，所以 `GET /mcp` 返回 405。
- **网页**发来的请求带有 `Origin`，其中的主机名必须和 `Host` 里的相同，否则返回 403。

## 查询限制和可用的程序

`GET /v1/capabilities` 返回这个 runtime 的限制和命令能用的程序。调用方启动时请求一次就够了，runtime 重启之后才会变。例如：

```json
{
  "version": "0.2.1",
  "max_output_chars": 12000,
  "commands": {"timeout_ms": 120000, "queue_ms": 30000, "max_concurrent": 3, "max_per_namespace": 2, "memory_bytes": 268435456, "processes": 64},
  "exec": {"timeout_ms": 3600000, "idle_timeout_ms": 600000, "max_per_namespace": 2, "output_bytes": 1048576, "retention_ms": 300000},
  "files": {"max_json_body_bytes": 2097152, "max_read_bytes": 268435456, "max_write_bytes": 268435456, "namespace_max_bytes": 1073741824},
  "fetch": {"default_policy": "public"},
  "programs": ["bash", "git", "jq", "python3"]
}
```

- **`/v1/bash` 的 HTTP 超时**至少是请求里的 `timeout_ms`，加上 `commands.queue_ms`，再加几秒。请求里没有写时限时，用 `commands.timeout_ms` 计算。超时太短的客户端会先断开连接，命令随之被取消。`/v1/exec` 启动命令之后就返回，它的超时是 `commands.queue_ms` 加几秒。
- `programs` 是命令在 `PATH` 里能找到的编程语言和常用工具。[给模型的工具](#给模型的工具)已经说明了它们，自己写说明时也可以使用。它只包含一份固定名单里的程序，其他程序也可能存在。
- 没有打开的功能不会出现：关闭了 bash 时没有 `commands` 和 `exec`，没有打开 fetch 时没有 `fetch`。没有 `commands.max_per_namespace` 时，一个 namespace 可以用完 `max_concurrent`。没有 `namespace_max_bytes` 时，所有 namespace 只有一个共同的配额。没有 `idle_timeout_ms` 时，后台命令可以一直空闲。
- `programs` 和 `max_concurrent` 要等 bash 第一次可用之后才有。
- 返回 404 时，runtime 是没有这个接口的旧版本。它还会忽略不认识的请求字段，见[兼容性](#兼容性)。

## 路径

- 沙箱里和接口里的路径相同：工作区是 `/workspace`，skills 是 `/skills`。
- 相对路径从 `cwd` 开始，`cwd` 默认是 `/workspace`。`cwd` 自己是相对路径时，从 `/workspace` 开始。
- 不能使用 `..`，也不能经过软链接，即使目标在工作区里。
- `/skills` 只读，里面的 `.env`，以及名字是 `.env` 的相对软链接指向的文件或目录，命令和文件接口都看不到。`read_bytes` 和 `write_bytes` 只能用于工作区。
- `/v1/list`、`/v1/stat`、`/v1/delete` 和 `/v1/move` 更严格：`path` 和 `cwd` 里不能有反斜杠，两端不能有空白字符。`/v1/tools/call` 的 `cwd` 也是这样。其他接口会把反斜杠当成 `/`，并去掉两端的空白字符。
- 名字末尾有空格的文件，在后面加一个 `/` 就可以访问，例如 `/workspace/a.txt /`。`/v1/list` 直接返回这种写法。

## 管理文件

```bash
curl -s http://localhost:8080/v1/list \
  -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"namespace": "user-1", "run_id": "run-1", "path": "/workspace", "limit": 2}'
# {"ok":true,"entries":[{"path":"/workspace/README.md","type":"file","size":1204,"mtime_ms":1761234567000},
#  {"path":"/workspace/src","type":"dir","mtime_ms":1761234560000}],"truncated":true,"next_cursor":"737263"}
```

- 这些接口不需要 bash。
- 分页时，每一页都重新读取目录。两页之间增加或删除的文件可能出现，也可能不出现，其他文件不会重复或遗漏。
- 删除和移动各在一步内完成。目录里有文件正在写入时返回 `destination_busy`，写入不受影响。
- 删除的目录先移到工作区根目录下的 `.runtime-trash`，在后台删除，失败时每 30 秒重试，启动时清空。配额马上释放，磁盘空间要等后台删完。
- 命令不受这些规则约束。命令和接口同时修改同一个目录时，效果和两个普通进程一样。

## 分段读取和修改文字

```text
POST /v1/read
{"namespace": "user-1", "run_id": "run-1", "path": "build.log", "start_line": 401, "max_lines": 200}
{"content":"…","ok":true,"bytes":0,"truncated":true,"size":40000,"start_line":401,"next_line":601}

POST /v1/edit
{"namespace": "user-1", "run_id": "run-1", "path": "main.rs", "old_string": "port = 80;", "new_string": "port = 8080;"}
{"ok":true,"bytes":40002,"truncated":false,"sha256":"…","replacements":1}
```

- 从 `next_line` 继续读，直到响应里没有它。各段接起来就是原文件，包括换行符。例外是有 `line_truncated` 的响应：它只有一个长行的开头，这一行的其余部分用 `/v1/read_bytes` 读取。
- `"start_line": -200` 返回最后 200 行，适合看日志。
- 没有写 `replace_all` 时，`old_string` 必须正好出现一次。出现多次时返回 400，文件不变。

## 管理工作区

`/v1/workspaces/list`、`/v1/workspaces/delete` 和 `/v1/workspaces/export` 可以看到所有 namespace 的名字，也能删除和下载任何一个工作区。它们只接受 `AGENT_RUNTIME_ADMIN_TOKEN`。没有设置它时，这些接口返回 404。它不能和 `AGENT_RUNTIME_TOKEN` 相同，也不能用来调用其他接口。

```bash
curl -s http://localhost:8080/v1/workspaces/list \
  -H "Authorization: Bearer $AGENT_RUNTIME_ADMIN_TOKEN" \
  -H 'Content-Type: application/json' -d '{"usage": true}'
# {"ok":true,"workspaces":[{"namespace":"user-1","namespace_hash":"9f86…","created_at_ms":1761000000000,
#  "last_used_at_ms":1761234567000,"active":false,"bytes":48213004}]}

curl -sf http://localhost:8080/v1/workspaces/export \
  -H "Authorization: Bearer $AGENT_RUNTIME_ADMIN_TOKEN" \
  -H 'Content-Type: application/json' -d '{"namespace": "user-1"}' -o user-1.tar
```

- 设置 `AGENT_RUNTIME_WORKSPACE_TTL_SECS` 之后，超过这个时间没有使用的工作区会被删除，不能恢复。默认是 0，不删除。最小是 600，最大是 315360000。启动时检查一次，之后每隔这个时间的四分之一检查一次，最长间隔一小时。停机的时间也计算在内。
- 读取和执行命令都算使用。正在使用的工作区不会被删除。管理接口的操作不算使用。
- 从旧版本升级后，已有的工作区从第一次被检查或列出时开始计时，重启不会重新计时。在下一次使用之前，列表里它们的 `namespace` 是空的。新的 namespace 的第一个请求还在进行时，例如一个很长的命令或上传，它也是空的。
- 名字、创建时间和最后使用时间保存在工作区根目录下的 `.runtime-meta`，只有运行 runtime 的用户能读。备份工作区时要保留文件的修改时间，它就是最后使用时间。
- 导出不需要工作区空闲，但是导出期间不能 reset。归档里的文件可能来自不同的时刻。

## skills

`AGENT_RUNTIME_SKILLS_ROOT` 下的每个目录是一个 skill，里面必须有 `SKILL.md`，还可以有脚本和存放变量的 `.env`。启动时读取一次，由 `GET /v1/skills` 返回。命令和 `/v1/read` 看到的是磁盘上现在的文件，所以修改 skill 之后要重启，两边才会一致。正好在修改时启动的命令可能失败，重试即可。路径里的软链接只在启动时解析一次：换掉链接之后，命令看到的仍然是旧目录，要等重启之后才能删除它。

- 目录名就是 skill 的名字：只能用小写字母、数字和连字符，不能以连字符开头，最多 64 个字符。
- 描述来自 `SKILL.md` 开头的 frontmatter，格式见 <https://agentskills.io/specification>。没有 frontmatter，或者里面没有能用的 `description` 时，用第一行不是标题的正文，最多 200 个字符。
- frontmatter 里只读取 `name` 和 `description`。`name` 和目录名不同时，用目录名并写一条警告。`description` 超过 1,024 个字符时截断。其他字段都被忽略，包括 `allowed-tools`：它不会限制 skill 或命令能做什么。
- `content` 和 `sha256` 总是对应整个文件，包括 frontmatter。客户端不要从 `content` 重新计算描述。
- `SKILL.md` 最大 65,536 字节，`.env` 最大 8,192 字节。
- 最多 128 个 skill，所有 `SKILL.md` 合计最大 1,048,576 字节。超过时拒绝启动。
- 能使用的 skill 里，runtime 必须能读取所有目录，它们最多 16 层，从 skill 自己的目录算起。子目录里的 `.env` 只能是文件、目录，或者指向 skills 根目录里面的相对软链接。所有 `.env` 和不能使用的目录合计最多 256 个。启动时不满足，bash 就不可用，`ok` 是 `false`。运行中不再满足时，所有命令和对 `/skills` 的读取都返回 500 `skills_invalid`。错误里有路径。

根目录里的其他内容这样处理：

| 内容 | 处理 |
| --- | --- |
| 普通文件 | 忽略 |
| 名字以点开头的目录或软链接，例如 `.git`，以及 `lost+found` | 跳过，不提示 |
| 不能使用的 skill：名字不合规、没有 `SKILL.md`、内容或 `.env` 有问题、是软链接 | 跳过，日志里有一条警告，并列在 `/v1/status` 的 `skills_skipped` 里。不影响 `ok` |

跳过的目录对命令是空的，文件接口也不能访问。里面的 `.env` 软链接指向的文件同样看不到，这些软链接只在启动时查找一次。文件接口按名字判断，所以也不能读取根目录下以点开头的文件。

`skills_skipped` 里的 `reason`：

| `reason` | 含义 |
| --- | --- |
| `name_invalid` | 目录名不合规 |
| `not_a_directory` | 是软链接或特殊文件 |
| `unreadable` | 目录打不开 |
| `skill_file_missing` | 没有 `SKILL.md` |
| `skill_file_invalid` | `SKILL.md` 太大、不是 UTF-8、没有正文，或者不是普通文件 |
| `env_invalid` | `.env` 有错误。`detail` 里有行号和变量名，没有变量的值 |

`.env` 每行一个 `名字=值`，前面可以有 `export`。值可以用一对单引号或双引号包起来，里面的内容原样使用，不展开变量，也不处理转义。以 `#` 开头的行是注释。变量名的限制见下一节。

## 命令的环境变量

`/v1/bash` 的 `env` 直接给命令设置变量。`skill_env` 按 skill 分层设置：后面的层覆盖前面的层，`env` 覆盖所有层。每一层的 `source` 有两种：

- `inline`：变量写在这一层的 `env` 里。
- `runtime-global`：使用 runtime 里那个 skill 的 `.env`。`skill_sha256` 要和 `/v1/skills` 里的 `sha256` 相同。不能和 namespace token 一起用。

一个请求里的变量，包括被覆盖的，合计最多 64 个，写成 JSON 数组 `[["名字","值"],…]` 最多 8,192 字节。单个值最多 2,048 字节。

下面的名字是保留的，不区分大小写。skill 的 `.env` 用同一份名单。

| 名字 | 原因 |
| --- | --- |
| `PATH`、`HOME` | 由 runtime 设置 |
| `AGENT_RUNTIME_*`、`AGENT_FETCH_*` | runtime 和 `fetch` 自己的参数 |
| `LD_*`、`DYLD_*`、`GLIBC_TUNABLES`、`GCONV_PATH`、`LOCPATH`、`NLSPATH`、`MALLOC_*`、`PROOT_*` | 程序启动时就起作用。proot 沙箱里，最先启动的是 proot 自己，那时还没有隔离 |
| `SHELL`、`ENV`、`BASH_*`、`SHELLOPTS`、`BASHOPTS`、`IFS`、`CDPATH`、`PWD`、`OLDPWD`、`SHLVL`、`PS4`、`PROMPT_COMMAND`、`GLOBIGNORE` | 改变 bash 怎样启动和解析命令 |
| `TMPDIR`、`TMP`、`TEMP` | 临时文件应该放在 `/tmp`，命令结束后清空。放进工作区会占用配额 |

需要其中某一个时，在命令里自己设置，例如 `TMPDIR=/workspace/tmp make`。

## 错误

```json
{"error": "workspace capacity limit exceeded", "code": "quota_exceeded", "retryable": false}
```

`error` 是给人和模型看的，程序用 `code` 和 `retryable` 判断：

- `retryable` 是 `true` 时，原样重发同一个请求，可能很快就会成功。这个请求没有启动命令，也没有修改文件，所以重发是安全的。响应里还有 `Retry-After: 1`，意思是一秒之后再试。重发的次数要有上限。
- `retryable` 是 `false` 时，4xx 由调用方解决，5xx 要由运维处理。

| `code` | 状态码 | `retryable` | 怎么处理 |
| --- | --- | --- | --- |
| `unauthorized` | 401 | `false` | 检查 token。namespace token 可能过期了，或者 `AGENT_RUNTIME_TOKEN` 更换过，要重新签发 |
| `forbidden` | 403 | `false` | [namespace token](#namespace-token) 不允许这个请求，或者 `AGENT_RUNTIME_TOKEN` 太短，不能签发它，或者 [`/mcp`](#mcp) 的请求来自别的网站的网页。`error` 里写着是哪一种 |
| `unsupported_media_type`、`invalid_json`、`invalid_body`、`invalid_argument` | 415、400、422、400 | `false` | 修改请求。错误里有字段名，没有传入的值 |
| `body_too_large` | 413 | `false` | 大文件改用 `/v1/write_bytes`。已经在用它时，调高 `x-runtime-max-bytes` |
| `body_incomplete` | 400 | `true` | 重新发送。runtime 正在停机时，还没有传完的上传也得到它 |
| `body_timeout` | 408 | `true` | 检查网络，再重新发送：太久没有收到请求体的新数据 |
| `path_not_allowed` | 403 | `false` | 换一个路径 |
| `permission_denied` | 403 | `false` | 用命令修改文件或目录的权限 |
| `path_not_found`、`wrong_file_type`、`name_too_long` | 400 | `false` | 换一个路径 |
| `not_utf8` | 400 | `false` | 改用 `/v1/read_bytes` |
| `file_too_large` | 413 | `false` | 下载时用 `offset` 和 `length` 分段。按行读取时改用 `/v1/read_bytes`。编辑时改用命令 |
| `invalid_patch` | 400 | `false` | 重新生成补丁 |
| `patch_conflict` | 409 | `false` | 重新读文件，再生成补丁或 `old_string` |
| `invalid_pattern` | 400 | `false` | 简化正则表达式 |
| `destination_busy` | 409 | `true` | 稍后原样重试：另一个请求正在写同一个文件，或者正在写要删除、移动的目录里的文件 |
| `destination_exists` | 409 | `false` | 换一个目标路径。目标是文件时，也可以设置 `overwrite` |
| `directory_too_large` | 413 | `false` | 用命令列出这个目录：条目太多，2 秒内读不完 |
| `content_changed` | 409 | `false` | 重新读文件：它的内容已经不是 `expected_sha256`，或者它已经不存在 |
| `namespace_active` | 409 | `false` | 等这个 namespace 的其他请求结束，再重试。`exec_ids` 是还在运行的后台命令，见[后台命令](#后台命令) |
| `reset_in_progress` | 409 | `true` | 稍后重试：这个 namespace 的另一次 reset 还没有结束 |
| `quota_exceeded` | 409 | `false` | 清理工作区，规则见下面的配额一节 |
| `quota_check_failed` | 500 | `false` | 通知运维 |
| `disk_full` | 507 | `false` | 磁盘满了，命令也不能启动。用 `/v1/delete` 删除不用的文件，或者通知运维 |
| `command_too_large` | 400 | `false` | 先把脚本写进文件，再执行它 |
| `too_many_commands` | 429 | `true` | 同时运行的命令已经到上限，排队也没有等到。命令没有运行，稍后重试。到的是这个 namespace 自己的上限时，`error` 里有说明，也可以先终止不需要的后台命令 |
| `resources_exhausted` | 503 | `true` | 进程、内存或文件描述符暂时不够，命令没有运行。稍后重试 |
| `bash_disabled` | 501 | `false` | runtime 的配置关闭了 bash，不要重试。文件接口可用 |
| `bash_unavailable` | 503 | `true` | 等待恢复。文件接口仍然可用 |
| `exec_not_found` | 404 | `false` | 重新创建。编号不存在、属于别的 namespace、已经过了保留时间，或者 runtime 重启过 |
| `too_many_execs` | 429 | `false` | 终止这个 namespace 里不用的后台命令，或者等它们结束 |
| `exec_exited`、`stdin_closed` | 409 | `false` | 不要再写标准输入。用 `/v1/exec/output` 查看结果 |
| `skills_invalid` | 500 | `false` | 通知运维：skills 目录里有不合格的内容 |
| `runtime_env_*` | 400 | `false` | 修改 `env` 或 `skill_env`。变量名合法时，`error` 里有变量名，例如 `runtime_env_reserved: PATH`；没有变量的值 |
| `route_not_found`、`method_not_allowed` | 404、405 | `false` | 检查地址和 runtime 的版本。文件不存在时不会返回 404，后台命令不存在时是 `exec_not_found` |
| `internal` | 500 | `false` | 通知运维。原因在服务端日志里 |

返回给调用方的错误里没有宿主机上的路径。完整的原因写在服务端日志里。bash 不可用的原因还可以在 `/v1/status` 的 `readiness_error` 里看到。

## 兼容性

- **不会改变**：已有字段的含义，已有错误码的状态码和 `retryable`。
- **随时可能增加，不另外通知**：接口、给模型的工具、可选的请求字段、响应里的字段、错误码和指标。所以客户端要忽略响应里不认识的字段。遇到不认识的错误码时，看状态码和 `retryable`。
- **请求里不认识的字段会被拒绝**，返回 422 `invalid_body`。所以把新的字段发给旧的 runtime 时，调用方马上就会知道，不会以为它起了作用。没有 `/v1/capabilities` 的 runtime 更旧，它忽略不认识的字段。`/mcp` 也忽略它们。
- `error` 的文字可能改写。它可以给模型看，程序的判断只用 `code` 和 `retryable`。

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
| `stopped` | 只用于后台命令：被 `/v1/exec/stop` 或 `/v1/reset` 终止 | -1 |
| `idle_timeout` | 只用于后台命令：太久没有人使用 | -1 |
| `error` | 只用于后台命令：启动之后 runtime 自己出错。原因在服务端日志里 | -1 |

以后可能增加新的值，遇到不认识的值时按失败处理。在 namespace 沙箱里，主进程是 1 号进程，内核忽略命令自己发给它、而它没有处理的信号：`kill $$` 没有作用，`abort()` 显示为 11 而不是 6。使用 proot 沙箱时，runtime 看不到命令收到的信号，`signal` 不可靠。

4xx 和 5xx 表示命令没有启动，或者 runtime 自己出错。

输出超过上限时保留开头和结尾，中间是一行 `[truncated: N bytes dropped]`，总长度不超过上限。`stdout_dropped_bytes` 和 `stderr_dropped_bytes` 是丢掉的字节数。

`cpu_ms` 和 `memory_peak_bytes` 是命令用掉的资源，除了 `error`，不管它怎样结束都有。后台命令结束之后，状态里也有。两个值都把命令的所有进程算在一起，也包括启动沙箱的部分。

- `cpu_ms`：CPU 时间，各个核相加，单位是毫秒。
- `memory_peak_bytes`：同一时刻最多用了多少内存。它包括内核在命令读写文件时新增的缓存，所以写一个 50 MiB 的文件，它就超过 50 MiB。已经在缓存里的文件不算，所以同一条命令再运行一次，数值可能小得多。内存不够时，内核会收回这些缓存，因此接近上限不一定表示程序需要这么多。内核早于 5.19 时没有这个字段。

## 后台命令

`/v1/exec` 启动一条命令，立刻返回编号。之后用编号读输出、写标准输入或者终止它。命令不依赖 HTTP 连接，适合长时间的构建和测试、开发服务器，以及需要输入的程序。命令、环境变量和沙箱都和 `/v1/bash` 相同。

```bash
api() { curl -s "http://localhost:8080$1" -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" -H 'Content-Type: application/json' -d "$2"; }

api /v1/exec '{"namespace": "user-1", "run_id": "run-1", "command": "make test", "timeout": "15m"}'
# {"exec_id":"5f0c…","state":"running","duration_ms":12,"timeout_ms":900000,"fetch_policy":"none"}

api /v1/exec/output '{"namespace": "user-1", "run_id": "run-1", "exec_id": "5f0c…", "wait_ms": 20000}'
# {"exec_id":"5f0c…","state":"running","duration_ms":840,"timeout_ms":900000,"fetch_policy":"none","chunks":[{"stream":"stdout","data":"ok  parser\n"}],"next_cursor":"11.0","dropped_bytes":0}

api /v1/exec/output '{"namespace": "user-1", "run_id": "run-1", "exec_id": "5f0c…", "cursor": "11.0", "wait_ms": 20000}'
# {"exec_id":"5f0c…","state":"exited","duration_ms":9210,"timeout_ms":900000,"fetch_policy":"none","termination":"exited","exit_code":0,"cpu_ms":8470,"memory_peak_bytes":187695104,"chunks":[],"next_cursor":"11.0","dropped_bytes":0}
```

### 读输出

- 第一次不写 `cursor`，之后把上次的 `next_cursor` 原样传回。只要内容还在缓冲区里，就可以从同一个位置重读，所以断线之后不会漏掉内容。
- 没有新内容时，最多等 `wait_ms`（上限 30 秒）。客户端的 HTTP 超时要比它长。
- 一直读到 `state` 是 `exited`。这一次的回答已经包含剩下的全部输出。
- 缓冲区满了之后丢掉最旧的内容，命令不会停下来等。`dropped_bytes` 是读取位置之后丢掉的字节数。
- 文本不会在一个字符中间断开。输出不是 UTF-8 时，用 `"encoding": "base64"` 取得原始字节。

### 写标准输入

- 创建时写 `"stdin": true` 才能写。否则命令读到的是空的输入，和 `/v1/bash` 一样。
- `POST /v1/exec/stdin` 用 `"data": "y\n"` 写入内容，用 `"eof": true` 关闭输入。两个字段可以放在同一个请求里。
- 命令没有及时读取时，只写入一部分。`bytes_written` 小于内容的长度时，从那里开始重发剩下的部分。没有全部写入时不会关闭输入。
- 命令自己关闭标准输入时，runtime 在命令结束之前不知道。写入仍然返回成功，但是没有人读这些内容。管道写满之后，`bytes_written` 是 0。

### 会话

`{"command": "bash", "stdin": true}` 就是一个会话：把命令逐行写进标准输入，目录、环境变量、`/tmp` 和后台进程会一直保留。一条命令什么时候结束、退出码是多少，要由调用方判断，例如在后面加一行 `echo "done $?"`，再等这一行出现。会读标准输入的命令要加上 `< /dev/null`，否则它会把后面的命令读走。没有终端，全屏程序不能使用。

每个后台命令有自己的沙箱。另一条命令看不到它的 `/tmp`，也连不上它监听的端口。要一起使用的程序，放在同一个会话里。

### 结束

- 主进程结束，后台命令就结束，它留下的其他进程会被杀掉。需要一直运行的程序要放在前台，不要加 `&`。
- `/v1/exec/stop` 直接用 SIGKILL 杀掉所有进程，不给程序收尾的时间，清理完成后才返回。重复调用没有影响。
- 后台命令运行时，`/v1/reset` 返回 409 和 `exec_ids`。加上 `"stop_execs": true` 时，先终止它们再删除。最多等 30 秒，还有其他请求占用（例如一个停住的上传）就返回 409。这时后台命令已经终止，但是什么都没有删除。还在排队等待启动的 `/v1/exec` 也会被取消，返回 `reset_in_progress`。`/v1/workspaces/delete` 没有这个选项，要先终止后台命令。
- 后台命令不跨重启保留。runtime 重启之后，旧的编号返回 `exec_not_found`，要重新创建。
- proot 沙箱里，5.2 以前的 proot 要等所有进程都结束才算结束，退出码取自最后结束的进程，见 [proot 沙箱](#proot-沙箱)。

### 限制

| 限制 | 默认值 | 环境变量 |
| --- | --- | --- |
| 每个 namespace 同时运行的数量。超出时返回 `too_many_execs` | 2 | `AGENT_RUNTIME_EXEC_MAX_PER_NAMESPACE` |
| 最长运行时间。请求里可以写更短的 `timeout` | 1 小时 | `AGENT_RUNTIME_EXEC_TIMEOUT_SECS` |
| 空闲时间：没有人读输出，也没有人写标准输入。`/v1/exec/list` 不算使用 | 10 分钟 | `AGENT_RUNTIME_EXEC_IDLE_SECS`，0 表示不限制 |
| 输出缓冲区，两个输出流合计，包括少量管理开销 | 1 MiB | `AGENT_RUNTIME_EXEC_OUTPUT_BYTES` |
| 结束之后还能读取的时间 | 5 分钟 | `AGENT_RUNTIME_EXEC_RETENTION_SECS` |
| 已经结束、还能读取的数量，所有 namespace 合计。超出时先删除最早结束的 | 64 | `AGENT_RUNTIME_EXEC_MAX_ENDED` |

- 后台命令和 `/v1/bash` 共用同时运行的命令数。所有 namespace 的后台命令合计总是给 `/v1/bash` 留出一个名额，除非总共只有一个。没有名额时先排队，等不到就返回 `too_many_commands`。
- 没有累计 CPU 时间的上限，只有时限和 CPU 速率的限制。
- `fetch` 的次数和并发按一条后台命令计算，所以一个很长的会话可能用完次数。

## 命令访问外网

运维打开 fetch 之后（`/v1/capabilities` 里有 `fetch`），命令可以用 `fetch` 发送 HTTP 请求，用法和退出码见 [fetch](fetch.md#使用)。

`/v1/bash`、`/v1/exec` 和 `/v1/tools/call` 的 `fetch_policy` 选择一个由运维定义的[策略](fetch.md#策略)，它决定这条命令能访问哪些站点。`none` 表示不能访问网络。没有写时使用 `/v1/capabilities` 里的 `fetch.default_policy`。使用 [namespace token](#namespace-token) 时，策略由 token 决定，请求只能改成 `none`。响应里的 `fetch_policy` 是实际使用的策略，没有打开 fetch 时是 `none`。策略由宿主程序选择，不要让模型选择。

名字的格式不对时返回 400，命令不运行。名字不存在时，命令照常运行，里面的 `fetch` 失败，退出码是 65，标准错误里有原因。

`fetch_credentials` 是命令访问网站时用的凭据，例如用户自己的访问令牌。名字由运维在策略里用 [`from_request`](fetch.md#每个用户自己的凭据) 定义，值是完整的请求头内容：

```json
{"namespace": "user-1", "run_id": "run-1", "command": "fetch https://api.code.example/user",
 "fetch_policy": "code-host-user", "fetch_credentials": {"code-host": "Bearer abc123"}}
```

转发请求的程序 broker 把值加到策略指定的请求上。和 `env` 里的变量不同，命令看不到它。最多 16 个值，连同名字合计 8 KiB。值里不能有换行，从文件读取时要去掉末尾的换行，否则返回 400。策略没有用到的名字会被忽略，所以每次都可以发送同样的内容。缺少策略需要的值时，命令照常运行，访问那个站点的 `fetch` 失败，退出码是 65。

## 命令能用什么

默认的 namespace 沙箱里，每条命令有自己的网络、进程编号和挂载。

- **文件**：可以写 `/workspace`、`/tmp` 和 `/dev/shm`。后两个是空的，命令结束后删除。`/dev/shm` 最多 64 MiB，计入这条命令的内存上限。`HOME` 是 `/tmp`，需要保留缓存时在命令里改到 `/workspace` 下面。内核早于 5.19 而且启用了 Landlock 时，不能把文件改名或硬链接到另一个目录，错误是 `Invalid cross-device link`。`mv` 不受影响，它会改为复制。
- **系统目录**：`/bin`、`/usr`、`/lib`、`/lib64` 和 `/skills` 只读，可以执行。`/etc` 只有登录 shell、用户名、时区、动态库和证书需要的文件，没有 `shadow` 和私钥。
- **更多目录**：由运维用 `AGENT_RUNTIME_SANDBOX_READONLY_PATHS` 添加，见下文。
- **网络**：只有本机回环。同一条命令里可以启动服务，再通过 127.0.0.1、`::1` 或 Unix socket 访问它。宿主机、runtime 的端口和其他命令都连不上，访问外部地址会报 `Network is unreachable`。访问外网只能用 [`fetch`](#命令访问外网)。设置 `SO_LINGER` 没有效果，关闭 socket 从不等待。不能创建 netlink socket，所以列出网卡会失败，例如 `ip` 命令、`getifaddrs()` 和 Node 的 `os.networkInterfaces()`。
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
- runtime 的用户不能有 skills 目录的写权限，否则启动时会有一条警告。工作区和 skills 不要放在宿主机的 `/tmp` 下面，因为 proot 自己要用它。
- `/v1/status` 的 `bash_sandbox_landlock_abi` 不是 0 时，命令使用 Landlock。它不可用时，`bash_sandbox_landlock_error` 说明原因。
- runtime 被强杀时，正在运行的命令不会跟着结束，要到 runtime 下次启动时才会被清理。用容器或者仓库里的 systemd 单元运行时，它们和 runtime 一起结束。
- 5.2 以前的 proot 会等所有后台进程结束，返回的是最后结束的进程的退出码。例如 `sleep 1 & exit 3` 返回 0。Debian 12 和 13 自带的 5.1.0 就是这样。
- 命令的环境里多一个 `PROOT_NO_SECCOMP=1`。没有它，Debian 和 Ubuntu 打包的 proot 5.4 不转换路径，命令找不到 `/workspace`。

## 容易忽略的行为

- `/v1/read` 和 `/v1/grep` 返回的 `bytes` 总是 0。
- `/v1/grep` 的正则表达式有语法错误时，把它当作普通文字搜索。
- `/v1/grep` 的 `truncated` 为 true 时，没有结果不代表工作区里没有这个内容。`truncated_by` 说明原因，`output` 的末尾也有同样的说明。这时可以缩小 `path` 再搜索。
- `/v1/grep` 按 UTF-8 编码的字节匹配，所以用中文搜索时找不到 GBK 等其他编码的文件里的同一个词。
- `timeout` 可以写秒数，或者带单位 `ms`、`s`、`m`、`h` 的数，例如 `1.5s`、`1m30s`。也可以用整数字段 `timeout_ms`，两者只能写一个。超过上限的值按上限执行，其他写法返回 400。
- 同时运行的命令有总的上限，每个 namespace 也可以有上限，超出的先排队。排队的时间不计入命令的 `timeout`，[客户端的超时](#查询限制和可用的程序)要留出这段时间。
- bash 不可用之后，runtime 自动重试，成功之后不用重启就恢复。间隔从 5 秒开始，每次加倍，最长 5 分钟。
  - 启动以来还没有成功过：一直重试，进程不退出，文件接口照常使用。`/v1/status` 显示最近一次失败的原因。
  - 成功过，后来出错：重试 `AGENT_RUNTIME_BASH_RECOVERY_ATTEMPTS` 次都失败时，进程退出，由外部重启。`/v1/status` 显示最初的原因。
  - `bash_failure` 是原因的类别，`readiness_error` 里有具体的原因，`bash_failed_at` 是开始不可用的时间。
- JSON 请求体的上限按 JSON 文本的长度计算。换行、引号和反斜杠编码之后各占两个字节。上限由 `AGENT_RUNTIME_MAX_JSON_BODY_BYTES` 设置，默认 2,097,152 字节。里面最多有 10,000 个值，超过时返回 422 `invalid_body`。
- 请求行和请求头合计最多 96 KiB，超过时返回 431。其中路径和查询参数最多 65,534 字节，超过时返回 414。请求不符合 HTTP 格式时，例如网址里有没有编码的空格，返回 400。这三种响应都没有 JSON 正文，之后连接会关闭。
- 写入失败时，之前创建的上级目录会留下来。

## 并行修改同一个文件

- 写入、上传和编辑先登记目标文件，再读取它。同一个文件同时只能有一个这样的请求，后来的得到 `destination_busy`，稍等一下再原样重发就可以。不同的文件互不影响。
- 读和写分成两个请求时，用 `expected_sha256` 防止覆盖别人的修改：把刚才读到的内容的 SHA-256 传进来，内容已经变了就返回 `content_changed`。写入、编辑和上传都会返回新内容的 `sha256`，连续修改时不用重新读取。
- 命令不受登记的约束。编辑进行时，如果有命令修改同一个文件，命令的修改可能丢失。
- 读取总是得到完整的旧内容或者完整的新内容。
- 覆盖文件时保留它原来的读、写、执行权限，去掉 setuid、setgid 和 sticky。

## 配额

- `AGENT_RUNTIME_WORKSPACE_MAX_BYTES` 限制所有工作区的合计，`AGENT_RUNTIME_NAMESPACE_MAX_BYTES` 限制每个 namespace。后者不设置时等于前者。合计时，每个 namespace 最多按它自己的上限计算。所以后者设得比前者小时，一个 namespace 写超之后不会占掉别人的份额。不设置时，一个 namespace 里的命令写满配额之后，所有 namespace 的文件接口都不能再写入新的内容。
- 只有写入、编辑、上传和 `fetch --output` 检查配额。命令自己写的文件不受限制，在命令结束时才计入用量；命令运行期间，每次写入之前也会重新计算这个 namespace 的用量。写超之后仍然可以执行命令，用它删除文件。
- 不增加文件大小的写入，超过配额时也能成功。
- 按文件大小计算，不按占用的磁盘块计算。没有读权限的目录和 128 层以下的文件不计入，日志里有一条警告。
- 在宿主机上直接修改工作区时，用量不会马上更新，要等这个 namespace 下一次执行命令，或者 runtime 重启。

## 重置、停机和崩溃

- `/v1/reset` 和 `/v1/workspaces/delete` 开始之后，客户端断开也会做完。这期间同一个 namespace 的其他请求等它结束，再次调用 reset 或者删除工作区得到 `reset_in_progress`。带 `stop_execs` 的 reset 还在等待时也是这样。
- runtime 在 reset 中途被强杀时，会留下一部分旧文件。没有收到 200，就要再调用一次。
- 接收请求体时，不管是上传还是 JSON，超过 `AGENT_RUNTIME_TRANSFER_IDLE_TIMEOUT_SECS`（默认 60，范围 1 到 3600）没有收到新的数据，就返回 `body_timeout`。客户端超过这个时间不接收响应时，连接被关闭。传输很慢但是一直有数据时，不受影响。
- 收到停机信号后，上传马上中断，命令被结束，其他响应最多再等大约 5 秒。正在执行的 reset 会做完。
- 启动时，runtime 先删除上一个进程被强杀时留下的命令目录和没有传完的文件，以及不存在的工作区的元数据，再接受请求，并在日志里写明数量和大小。
- `.<文件名>.agent-runtime-<16 位十六进制>.tmp` 这种文件名是保留的。启动时会删掉所有这种名字的普通文件，包括命令自己创建的。
- 两个 runtime 不能共用一个工作区根目录。后启动的会写一条警告，跳过上面的清理。在先启动的结束之前，它不会自动删除过期的工作区。

## 上传的参数

`/v1/write_bytes` 的参数放在请求头里，或者放在查询参数里。请求头里直接放 UTF-8，不做百分号解码。不能在请求头里发送 UTF-8 的客户端使用查询参数，值用百分号编码，`+` 要写成 `%2B`。查询参数会出现在反向代理的访问日志里。

不认识的 `x-runtime-*` 请求头返回 400，和请求体里不认识的字段一样。不认识的查询参数会被忽略，因为反向代理等程序会加上自己的参数。

## 健康检查和指标

| 接口 | token | 含义 |
| --- | --- | --- |
| `GET /healthz` | 不需要 | 进程能够回应请求。bash 不可用时仍然是 200 |
| `GET /readyz` | 不需要 | 和 `/v1/status` 的 `ok` 相同，不满足时返回 503 |
| `GET /v1/status` | `AGENT_RUNTIME_TOKEN` | 给运维看的完整状态，总是 200 |
| `GET /metrics` | `AGENT_RUNTIME_TOKEN` | Prometheus 文本格式的指标 |

`/readyz` 返回 503 时，编排系统通常会停止转发所有请求，包括不需要 bash 的文件接口。工作区在 runtime 所在的机器上，换一个实例也读不到。所以只有一个实例，或者按 namespace 固定分配实例时，建议只用 `/healthz`，再给指标 `agent_runtime_bash_ready` 设置告警。

`agent-runtime healthcheck` 请求本机的 `/healthz`，用退出码表示结果，只需要 `AGENT_RUNTIME_ADDR`。镜像里的 `HEALTHCHECK` 使用它。

| 指标 | 含义 |
| --- | --- |
| `agent_runtime_bash_ready` | 0 表示 bash 不可用。配置关闭了 bash 时没有这个指标 |
| `agent_runtime_commands_active` | 正在运行或正在清理的命令数 |
| `agent_runtime_commands_total{result}` | 已经启动的命令怎样结束，包括后台命令：`termination` 的值，或者 `error`（runtime 自己出错） |
| `agent_runtime_execs_running` | 还没有结束的后台命令数 |
| `agent_runtime_execs_ended` | 已经结束、还能读取输出的后台命令数 |
| `agent_runtime_requests_total{op,code}` | 请求数。`op` 是接口名，不存在的地址是 `unknown`。`code` 是错误码，成功时是 `ok`。[模型的错误](#给模型的工具)也按错误码计算，虽然状态码是 200。MCP 协议的错误是 `invalid_argument` |
| `agent_runtime_request_duration_seconds{op}` | 从收到请求到开始回答的时间 |
| `agent_runtime_workspace_bytes` | 所有工作区的用量。正在运行的命令写的文件，要等命令结束才计入 |
| `agent_runtime_workspace_limit_bytes` | 工作区的配额 |
| `agent_runtime_trace_write_failures_total` | 没有写进 trace 的记录数 |

broker 没有 HTTP 接口。它的计数器写进自己的日志：有变化时每分钟一行，退出时一行，以 `agent-fetch-broker: counters` 开头，后面是 JSON。
