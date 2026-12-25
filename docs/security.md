# 安全

## 信任模型

一个 runtime 只服务一个可信的宿主程序。拿到 `AGENT_RUNTIME_TOKEN`，就能读写所有工作区、执行命令。只应该访问一个工作区的程序，用宿主程序签发的 [namespace token](api.md#namespace-token)。用户电脑上通过 [MCP](api.md#mcp) 使用工具的程序也是这样，因为用户能读取它的配置。完整的说明见[信任模型](api.md#信任模型)。

不可信的是命令本身：它们可能由模型生成，也可能受到外部内容的影响。沙箱的目标是，一条命令只能影响自己的工作区和自己的资源配额。

| 命令能做什么 | 靠什么限制 |
| --- | --- |
| 读写文件 | 只看得到自己的 `/workspace`、`/tmp` 和 `/dev/shm`，只读的 `/skills` 和系统目录，见[命令能用什么](api.md#命令能用什么) |
| 用 CPU、内存和进程 | 每条命令一个 cgroup，外面还有容器或单元的总上限 |
| 访问网络 | 只有自己的回环网络。访问外网只能用 `fetch`，由独立的 broker 检查每个地址 |
| 影响其他进程 | 每条命令有自己的进程编号空间，看不到也不能结束其他进程 |
| 提升权限 | 没有 capability，`no_new_privs`，seccomp 禁止挂载、`ptrace` 和新建命名空间，内核支持时还有 Landlock |

命令和 runtime 共用一个内核。内核漏洞可能突破这些限制，所以要及时更新内核。运行完全不可信的代码时，把 runtime 放在单独的虚拟机里。

## 两种沙箱

| | namespace（默认） | proot |
| --- | --- | --- |
| 实现 | Linux 命名空间、只读挂载、seccomp、Landlock | 用 `ptrace` 改写路径、seccomp、Landlock |
| 文件 | 看不到的目录不存在 | 靠改写路径。内核支持 Landlock 时，还限制命令能访问的目录 |
| 网络、进程、用户 | 每条命令有自己的 | 和 runtime 共用。见[差别](api.md#proot-沙箱) |
| 需要 | 普通用户能创建 user namespace | 安装了 `proot` |
| 适合 | 默认 | 只适合互相信任的调用方，而且系统不能用 namespace |

runtime 不会自己换成 proot。namespace 不可用时，bash 不可用，`/v1/status` 写明原因。只有设置了 `auto` 或 `proot` 才会使用它。看 `bash_sandbox` 知道实际用的是哪一种。

## 秘密放在哪里

| 秘密 | 谁能看到 |
| --- | --- |
| `AGENT_RUNTIME_TOKEN`、`AGENT_RUNTIME_ADMIN_TOKEN` | runtime 进程。命令看不到 runtime 的环境变量 |
| namespace token | 拿到它的程序，到期之前都能使用。runtime 不保存它，只检查签名 |
| skill 的 `.env` | runtime 进程。只有请求里用到这个 skill 时，变量才交给那条命令，之后命令就能读取和输出它们。用 namespace token 的请求不能用到它们 |
| fetch 的密钥 | runtime 和 broker，命令看不到 |
| fetch 策略里用 `value_file` 的凭据 | 只有 broker。命令能用它访问指定的站点，但是看不到值，除非网站把请求头原样返回，见[策略](fetch.md#策略) |
| 请求里的 `fetch_credentials` | 宿主程序、runtime 和 broker，runtime 只保留到命令结束。命令和上一行一样看不到值，见[每个用户自己的凭据](fetch.md#每个用户自己的凭据) |

- 不要把秘密放进 skills 目录的其他文件、`AGENT_RUNTIME_SANDBOX_READONLY_PATHS` 或者镜像：所有命令都能读取。
- skills 目录里只放 skill。
- 日志、trace、审计和错误里没有 token、凭据、变量的值和请求正文。

## 接受的风险

- **数据可以发送到外网。** 默认的 `public` 策略允许访问所有公网地址，命令可以把工作区的内容发送出去。需要限制时，用带 `allow_hosts` 的[策略](fetch.md#策略)，或者把默认策略设成 `none`。允许的站点仍然可以接收数据。
- **命令可以写满工作区所在的文件系统。** 配额不管命令写的文件，所以要给工作区一个大小固定的文件系统，见[存储](deployment.md#存储)。
- **命令之间争用资源。** 同时运行的命令共用总上限，后台命令也算在内，而且没有给其他命令留出名额。没有设置 `AGENT_RUNTIME_MAX_COMMANDS_PER_NAMESPACE` 时，一个 namespace 可以用完所有名额，其他 namespace 的命令只能排队，见[容量规划](deployment.md#容量规划)。
- **同一个 namespace 的请求互相可见。** 它们共用工作区和后台命令，所以签发了 namespace token 之后，不要在这个 namespace 里运行带有秘密或者策略更宽的命令，见 [namespace token](api.md#namespace-token)。
- **namespace token 不能单独作废。** 所以有效期要短，见 [namespace token](api.md#namespace-token)。
- **工具的结果会影响模型。** 命令下载的内容和工作区里的文件可能含有写给模型的指令。通过 [MCP](api.md#mcp) 连接的程序往往还有别的工具，例如在用户的电脑上执行命令，runtime 的沙箱管不到它们。
- **端口没有加密。** 只对宿主程序和拿到 namespace token 的程序开放，跨主机时在前面加 TLS。
