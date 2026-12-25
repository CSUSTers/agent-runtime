# fetch

命令没有外网。打开 fetch 之后，沙箱里的 `fetch` 命令可以发送 HTTP 和 HTTPS 请求。请求经过 runtime 交给 `agent-fetch-broker`，由它检查地址、限制大小、写审计记录，再访问外网：

```text
沙箱里的 fetch ──继承的描述符──> runtime ──Unix socket，签名的请求──> broker ──> 外网
```

命令拿不到 broker 的地址和密钥。broker 看不到工作区。

## 部署

### 用 Docker Compose

先完成[部署](deployment.md#用-docker-compose-部署)，再执行：

```bash
cp deploy/broker.env.example deploy/broker.env
install -d -m 0755 deploy/fetch
docker run --rm --user 0:0 -v "$PWD/deploy/fetch:/fetch" agent-runtime sh -c \
  'umask 077; head -c 32 /dev/urandom > /fetch/hmac.key; chgrp 10001 /fetch/hmac.key; chmod 0440 /fetch/hmac.key'
docker compose -f docker-compose.yml -f docker-compose.fetch.yml up -d --build --wait
```

中间的命令生成 runtime 和 broker 共用的密钥。它属于 root，只有组 10001（两个容器都在里面）能读取。

以后的每条 `docker compose` 命令都要带上两个 `-f`。也可以在 `.env` 里写 `COMPOSE_FILE=docker-compose.yml:docker-compose.fetch.yml`。

检查：`/v1/status` 里 `fetch_ready` 是 `true`，下面的响应里 `stderr` 以 `HTTP 200 OK` 开头：

```bash
token=$(sed -n 's/^AGENT_RUNTIME_TOKEN=//p' deploy/runtime.env)
curl -s -H "Authorization: Bearer $token" -H 'Content-Type: application/json' http://127.0.0.1:8080/v1/bash \
  -d '{"namespace":"demo","run_id":"1","command":"fetch --headers https://example.com/ > /dev/null"}'
```

### 用 systemd 部署

先按[部署](deployment.md#用-systemd-部署)安装 runtime，再执行：

```bash
sudo install -m 0755 target/release/agent-fetch-broker /usr/local/bin/
sudo install -d -m 0755 /etc/agent-fetch
sudo install -m 0600 deploy/broker.env.example /etc/agent-fetch/broker.env
printf 'AGENT_FETCH_PEER_UID=%s\nAGENT_FETCH_PEER_GID=%s\n' "$(id -u agent-runtime)" "$(id -g agent-runtime)" |
  sudo tee -a /etc/agent-fetch/broker.env > /dev/null
openssl rand -out /tmp/hmac.key 32
sudo install -o root -g agent-runtime -m 0440 /tmp/hmac.key /etc/agent-fetch/hmac.key
rm /tmp/hmac.key
sudo install -m 0644 deploy/systemd/agent-fetch-broker.service /etc/systemd/system/
sudo install -D -m 0644 deploy/systemd/fetch.conf /etc/systemd/system/agent-runtime.service.d/fetch.conf
sudo systemctl daemon-reload
sudo systemctl enable --now agent-fetch-broker
sudo systemctl restart agent-runtime
```

### DNS

broker 只使用 `AGENT_FETCH_DNS_SERVERS`，不缓存结果。示例里是公共 DNS，运营者能看到命令访问的域名，可以换成自己的。用内网的 DNS 服务器没有问题：禁止内网地址的规则只针对请求的目标。

### 防火墙

broker 自己拒绝内网、回环、链路本地、云的元数据服务、`168.63.129.16` 和其他保留地址，对每次重定向和每个解析结果都检查。防火墙是第二道限制，在 broker 有漏洞时仍然有效，生产环境建议加上。

- `AGENT_FETCH_DENY_CIDRS`：加上这个部署自己的公网地址，否则命令可以从外面访问它们。
- compose 部署：`sudo nft -f deploy/agent-fetch-egress.nft` 禁止 broker 的网桥访问主机和内网。先在两个集合里补上自己的公网地址。DNS 服务器在内网，或者策略里有 `private_targets` 时，在 `forward` 链的开头加上允许它们的规则。规则要由系统的 nftables 服务加载，主机重启之后才会保留。
- systemd 部署：用 `systemctl edit agent-fetch-broker` 加 `IPAddressDeny=`，例如 `IPAddressDeny=10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 169.254.0.0/16 168.63.129.16 fc00::/7`，用 `IPAddressAllow=` 放开 DNS 服务器。

用 broker 的网络启动一个容器，可以检查 compose 部署的规则。换成主机的内网地址和一个打开的端口，应该连不上：

```bash
docker run --rm --network agent-runtime_fetch-egress agent-runtime \
  timeout 3 bash -c 'exec 3<>/dev/tcp/192.168.1.10/22' && echo '没有被禁止'
```

## 使用

```bash
fetch https://example.com/data.json | jq .              # GET，正文写到标准输出
fetch --follow --output data.zip https://example.com/z  # 跟随重定向，保存到工作区
fetch https://api.example/items name=book count:=3      # POST，JSON：{"name":"book","count":3}
fetch --form https://api.example/login user=a           # 表单
fetch https://api.example/upload file@report.pdf        # multipart 上传
fetch PUT https://api.example/items/1 @body.json Content-Type:application/json
echo '{}' | fetch https://api.example/items @-          # 正文来自标准输入
fetch https://api.example/me 'X-Request-Id:42'          # 请求头
```

`fetch --help` 显示用法、选项和退出码，模型也可以用它。

| 选项 | 含义 |
| --- | --- |
| `--follow` | 跟随 301、302、303、307 和 308 的重定向。默认只返回重定向的响应 |
| `--output <路径>` | 把正文保存到工作区，检查配额。命令里用 `>` 重定向的文件不检查 |
| `--headers` | 把状态行和响应头写到标准错误 |
| `--check-status` | 状态码是 4xx 或 5xx 时，退出码是 22 |
| `--timeout <时间>` | 例如 `500ms`、`30s`、`1m30s`。默认 30 秒。比 `AGENT_FETCH_TOTAL_TIMEOUT_MS` 长时，到了那个上限就结束，标准错误里会说明原因 |
| `--raw @<文件>` 或 `@-` | 原样发送文件或标准输入 |
| `--form` | 用表单代替 JSON |

| 退出码 | 含义 |
| --- | --- |
| 0 | 成功，包括 4xx 和 5xx。管道里的下一个程序（例如 `head`）不再读取时，也是 0 |
| 2 | 参数写错了 |
| 22 | 用了 `--check-status`，状态码是 4xx 或 5xx |
| 28 | 超时 |
| 65 | 被策略或限制拒绝：地址、站点、缺少的凭据、大小或工作区的配额 |
| 69 | 连不上：broker、DNS、TLS 或对方的问题，也包括请求次数用完、策略是 `none`，以及不是在 runtime 执行的命令里使用 |
| 70 | 写文件失败 |

原因在标准错误里。

网站没有收完上传的内容就返回了完整的响应时，请求到此结束，剩下的内容不再发送。退出码仍然由响应决定。

重定向到别的站点时，只保留 `Accept`、`Accept-Language`、`Range` 和 `User-Agent`，以及 `AGENT_FETCH_REDIRECT_KEEP_HEADERS` 里的请求头。

### 其他程序的 HTTPS

`fetch proxy -- <命令>` 启动一个本地代理，并给这条命令设置 `HTTPS_PROXY`。适合 `git`、`pip`、`npm` 这类只能通过代理访问外网的程序：

```bash
fetch proxy -- git clone https://code.example/project.git
```

只有策略里写了 `"allow_connect": true` 才能用，而且只能用 namespace 沙箱，只能连接 443 端口。代理用的是隧道，broker 看不到里面的内容，所以：

- 不能注入凭据，也不能限制路径。审计里只有站点、地址、字节数和时间。
- 几个站点共用一个 CDN 时，实际访问的站点可能不是隧道的目标。
- 一个隧道算一个请求，从打开到关闭一直占用一个并发名额，也受总时间和大小的限制。安装很多软件包时，要调高这些限制。

## 策略

策略决定一条命令能访问哪些站点。没有策略文件时，只有 `public`，它允许所有公网地址。策略文件是 JSON，[deploy/fetch-policies.example.json](../deploy/fetch-policies.example.json) 是完整的例子：

```json
{
  "policies": {
    "public": {},
    "code-host": {
      "allow_hosts": ["code.example", "*.code.example"],
      "credentials": [
        {"host": "api.code.example", "header": "Authorization", "value_file": "/etc/agent-fetch/code-host.header"}
      ]
    }
  }
}
```

| 字段 | 含义 |
| --- | --- |
| `allow_hosts` | 只允许这些站点。`*.code.example` 不包括 `code.example` 自己。没有写端口时是 80 和 443，其他端口写成 `code.example:8443`。没有这个字段时，允许所有公网站点 |
| `credentials` | broker 给发往这个站点的 HTTPS 请求加上请求头，命令看不到值。值来自文件 `value_file`，或者来自[启动命令的请求](#每个用户自己的凭据)。策略必须写 `allow_hosts`，可以是空的 `[]`。站点必须在 `allow_hosts` 里，或者是 `private_targets` 里的一个服务。每次请求单独判断：重定向到别的站点时不带，重定向到这个站点时会加上。使用这个策略的命令收不到 `Set-Cookie` |
| `private_targets` | 允许访问一个内网服务：`host`、`port`、它的地址所在的 `cidrs`，以及可选的 `ca_file`，内容是额外信任的 CA 证书，只用于这个服务。`cidrs` 必须在 `10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`、`100.64.0.0/10` 或 `fc00::/7` 里面。`AGENT_FETCH_DENY_CIDRS` 和云的元数据地址仍然禁止 |
| `allow_connect` | 允许 `fetch proxy`，需要 `allow_hosts` |

打开策略：

1. 把文件放到 `deploy/fetch/policies.json`（systemd 部署是 `/etc/agent-fetch/policies.json`），在 broker 的配置文件里设置 `AGENT_FETCH_POLICY_FILE=/etc/agent-fetch/policies.json`。
2. 凭据文件的内容就是请求头的值，例如 `Bearer abc123`。只有 broker 的用户能读取，否则 broker 拒绝启动：

   ```bash
   # compose。systemd 部署用 sudo chown agent-fetch 和 chmod 0400
   docker run --rm --user 0:0 -v "$PWD/deploy/fetch:/fetch" agent-runtime \
     sh -c 'chown 10002:10002 /fetch/code-host.header; chmod 0400 /fetch/code-host.header'
   ```

3. 重启 broker。文件有错时它不启动，日志里写着原因。`docker compose restart agent-fetch-broker` 就可以，变量有改动时用 `up -d`。
4. 调用方在 `/v1/bash`、`/v1/exec` 或 `/v1/tools/call` 里写 `"fetch_policy": "code-host"`，使用 [MCP](api.md#mcp) 时写在请求头里。没有写时，用 `AGENT_RUNTIME_FETCH_DEFAULT_POLICY`。策略也可以写进 [namespace token](api.md#namespace-token)，用它的请求除了 `none`，不能选择别的策略。名字不存在时，`fetch` 失败，不会退回 `public`。`none` 表示这条命令不能访问网络。

注意：

- 要限制没有写 `fetch_policy` 的请求，就修改默认策略。策略由宿主程序选择，不要让模型选择。
- 网站如果把收到的请求头原样返回，命令就能看到凭据，所以要用权限最小的凭据。
- 只写 `private_targets`、不写 `allow_hosts` 时，命令可以把内网的内容发送到公网。只访问内网服务时写 `"allow_hosts": []`。
- 策略只在 namespace 沙箱里可靠。同一个工作区的命令可以通过文件交换内容，所以策略不能隔开它们。
- 修改策略之后，也修改策略版本（compose 部署是 `DEPLOY_FETCH_POLICY_VERSION`），审计记录里就能分清是哪一版。两边的版本不同时，所有请求都失败，所以要一起重启。

### 每个用户自己的凭据

文件里的凭据对所有命令都一样。要用每个用户自己的令牌时，用 `from_request` 代替 `value_file`，后面是自己取的名字，最多 64 个字母、数字、`-`、`_` 或 `.`：

```json
{"host": "api.code.example", "header": "Authorization", "from_request": "code-host"}
```

宿主程序启动命令时，在 `fetch_credentials` 里发送这个名字的值，见[命令访问外网](api.md#命令访问外网)。策略决定值能发到哪里，宿主程序决定用谁的值，命令和模型都看不到。没有发送时，broker 拒绝发往这个站点的 HTTPS 请求，命令的标准错误和审计里写着缺少的名字。其他规则和文件里的凭据一样。

## 限制

默认值适合 API 请求和普通的下载，见[配置](configuration.md)里 runtime 的 fetch 一节和 broker 的限制一节。请求次数、并发和两个正文大小在 runtime 和 broker 里都有，较小的值生效，broker 的日志和 `/v1/status` 的 `fetch_warning` 会写明。调高时两边都要改。

下载大文件时，要一起调高响应的两个大小和总时间。例如 200 MiB：

```bash
# broker.env
AGENT_FETCH_RESPONSE_NETWORK_MAX_BYTES=209715200
AGENT_FETCH_RESPONSE_DECODED_MAX_BYTES=209715200
AGENT_FETCH_TOTAL_TIMEOUT_MS=300000
# runtime.env
AGENT_RUNTIME_FETCH_MAX_RESPONSE_BYTES=209715200
```

命令还要写 `--timeout 5m`，因为它的默认值是 30 秒。

## 更换密钥

broker 可以同时接受新旧两个密钥，所以两边可以先后重启。每次重启仍然会中断正在进行的请求，重启 runtime 还会取消正在运行的命令。步骤：

1. 把现在的 `hmac.key` 改名为 `hmac.previous.key`，用部署时的命令生成新的 `hmac.key`。
2. 在 `broker.env` 里设置 `AGENT_FETCH_HMAC_PREVIOUS_KEY_FILE=/etc/agent-fetch/hmac.previous.key`，重启 broker，再重启 runtime。用 compose 时：

   ```bash
   docker compose -f docker-compose.yml -f docker-compose.fetch.yml up -d --force-recreate --no-deps agent-fetch-broker
   docker compose -f docker-compose.yml -f docker-compose.fetch.yml up -d --force-recreate --no-deps agent-runtime
   ```

   runtime 要重新创建，因为它挂载的是单个文件，`restart` 看到的还是旧文件。
3. 检查 `fetch_ready`。然后去掉这个变量，删除 `hmac.previous.key`，再重新创建 broker。

密钥泄露时，不要保留旧密钥：直接换掉，同时重启两边。

## 审计

broker 给每个请求写两行 JSON：开始时一行 `start`，结束时一行 `completion`。写不进审计时，请求失败，恢复之后的第一条记录是 `outage`，写明缺了多少条。

- 有：时间、方法、目标站点、策略和它的版本、状态码、实际连接的地址、重定向经过的站点、字节数、用时，以及被拒绝或中断的原因。
- 没有：URL 的路径和参数、请求头的值、正文和 broker 加上的凭据。参数和正文只有长度和散列值。
- namespace、run_id 和命令编号是 SHA-256。知道原来的名字时，可以算出同样的散列值再查找：`printf %s user-1 | sha256sum`。

默认不轮转，示例的配置文件里设置成每个文件 100 MiB，保留 5 个旧文件。

次数用完之后被拒绝的请求也有这两行。命令不停地重试时，审计文件增长得很快，所以应该打开轮转。

## 排查

命令的标准错误、`/v1/status` 的 `readiness_error` 和 `fetch_warning`，以及 broker 的日志里都有原因。

| 现象 | 处理 |
| --- | --- |
| broker 启动就退出，`required and missing or blank: ...` | 设置列出的变量 |
| `authentication failed` | 两边的密钥、策略版本或者 `AGENT_FETCH_PEER_UID`、`AGENT_FETCH_PEER_GID` 不同 |
| `/v1/status` 里的 `fetch broker unavailable` | broker 没有运行，或者 socket 的目录没有共享 |
| 所有域名都解析失败 | `AGENT_FETCH_DNS_SERVERS` 不通，或者被防火墙禁止 |
| 退出码 65，内网地址 | 这是默认行为。需要访问时，用 `private_targets` |
| 公网站点也报告 `target resolves to a restricted address` | DNS 返回了保留地址。常见原因是主机上的代理软件用 `198.18.0.0/15` 里的假地址回答所有 DNS 查询。让 broker 的 DNS 查询绕过它，或者换一个返回真实地址的 DNS 服务器 |
| 请求次数用完 | 调高两边的 `MAX_REQUESTS`，较小的一个有效。一条后台命令从头到尾共用一个次数 |
