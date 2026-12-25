# Integration guide

For everybody who connects a program to a running agent-runtime. It follows the order in which the questions come up. All fields are in the [OpenAPI description](openapi.yaml), and [examples](../examples) contains two complete programs. How to start the runtime is in the [README](../README.md).

```text
user ── your program ── model
             │
       agent-runtime ── command in a sandbox ── fetch ── broker ── internet
```

Your program is the only one that the runtime trusts. With `AGENT_RUNTIME_TOKEN` it can use every workspace, so neither users nor the model may see this token, and only your program and [programs with a token for one namespace](#9-programs-that-you-do-not-trust) may reach the port. The model only sees the tools and the text of their results. Whose workspace it is, which sites are allowed and which secrets exist is decided by your program.

## 1. Choose the endpoints

| You have | Use |
| --- | --- |
| Your own agent loop | `GET /v1/tools` and `POST /v1/tools/call` |
| A program that can use MCP servers | `POST /mcp`, see [below](#mcp) |
| No model: uploads, a file browser, a build job | `/v1/bash`, `/v1/list`, `/v1/read_bytes` and so on |

They work on the same workspaces, so you can mix them.

## 2. Choose the namespaces

A namespace is a workspace. It exists from its first use until it is [deleted](#8-clean-up).

- One per user keeps files from one conversation to the next. One per conversation or task keeps them apart and makes cleaning up simple. Start the name with your application, for example `shop:user:42`.
- Build the name from an identity that your program has checked. If it comes from the model or from a message, one user can open the files of another.
- Runs in the same namespace share the files and can disturb each other, for example when both change the same file.

`run_id` is a mark of your choice for one run. The logs and the trace contain its SHA-256 hash, so that you can find what belongs to a run.

## 3. The tool loop

1. `GET /v1/tools` returns `name`, `description` and `input_schema` of every tool. The descriptions already contain what a model has to know about this deployment: time limits, installed programs, network access and skills. Read it at the start of each conversation instead of copying it into your code. The answer stays the same until the deployment changes, so prompt caching works. No description is longer than 1024 characters, because some model APIs refuse longer ones. With many skills their descriptions are cut to fit. Then put the list from `GET /v1/skills` into your prompt.
2. Give the tools to the model. Some model APIs call the field with the schema `parameters`.
3. Pass each call on. `arguments` can be an object, or the string that some model APIs return:

   ```text
   POST /v1/tools/call
   {"namespace": "shop:user:42", "run_id": "run-1", "name": "bash", "arguments": {"command": "make test"}}
   ```

4. Give `text` back to the model. If `is_error` is true, the call was wrong, for example because the file does not exist, and the model can correct it. A command that ran is not an error, even if it failed: its exit code is part of the text. `result` contains the details for your program.

An answer with another status than 200 is for your program and not for the model, see [Errors](#5-errors).

## 4. Time

- **Timeout of your HTTP client.** A command may first wait for a free slot, so allow `queue_ms` + `timeout_ms` from `commands` of `GET /v1/capabilities`, and a few seconds more, but at least 35 seconds, because `bash_output` can wait for 30.
- **Stop.** Close the connection, and the command ends with all its processes.
- **Longer work.** The model can start a command with `background`, look at its output and stop it. It keeps running when your program is gone, but not when the runtime restarts, and it has its own limits (`exec` in the capabilities). Your program can find and stop such commands with `/v1/exec/list` and `/v1/exec/stop`.

## 5. Errors

Every error has the same form:

```json
{"error": "another request is using this file, try again", "code": "destination_busy", "retryable": true}
```

- Decide with `code` and `retryable`. The text can change.
- `retryable: true` means that nothing has happened and that the same request can succeed soon. Wait as long as `Retry-After` says, and give up after a few attempts.
- If there is no answer at all, you do not know how far a command has come. Do not repeat it automatically, let the model look first. Reading can always be repeated, and so can writing the same content. Only `bash_output` does not return the output of a lost answer again: `/v1/exec/output` does, from the `next_cursor` in the `result` of the last answer that arrived.

What your program has to handle when it calls tools:

| `code` | What to do |
| --- | --- |
| `unauthorized`, `forbidden` | Your configuration is wrong |
| `too_many_commands` | Repeat. If it happens often, the deployment is too small, or one user needs a [limit](configuration.md) |
| `bash_unavailable` | Repeat a few times. The tools for files still work |
| `disk_full`, `internal` and every other 5xx that is not `retryable` | Tell the operator |

A full workspace (`quota_exceeded`) is something that the model sees, because it can delete files. This only helps if `AGENT_RUNTIME_NAMESPACE_MAX_BYTES` limits each workspace: without it, one user can use up the space of all.

An unknown field in a request is an error. So you notice when your program expects something that an older runtime does not have.

## 6. Files

```bash
# A file of the user into the workspace
curl -s http://127.0.0.1:8080/v1/write_bytes -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'x-runtime-namespace: shop:user:42' -H 'x-runtime-run-id: run-1' -H 'x-runtime-path: uploads/orders.csv' \
  --data-binary @orders.csv

# A result out of it
curl -sf http://127.0.0.1:8080/v1/read_bytes -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'Content-Type: application/json' -o report.pdf \
  -d '{"namespace": "shop:user:42", "run_id": "run-1", "path": "report.pdf"}'
```

- Most HTTP libraries cannot send a name like `Müller.csv` in a header. Send the path in the query instead, percent-encoded: `/v1/write_bytes?path=uploads/M%C3%BCller.csv`.
- Tell the model where an upload is. It does not notice by itself.
- `/v1/list` shows what is there. Treat names and contents as input from a stranger: offer files as downloads, and never show HTML from a workspace on the domain of your application.

## 7. Network and secrets

Commands have no network. If the operator has set up the [broker](fetch.md) (Chinese), they can send HTTP requests with `fetch`. With `fetch_policy` your program chooses for each call which sites are allowed, `none` for no network. Read the tools with the same value, for example `GET /v1/tools?fetch_policy=none`, because the description of `bash` tells the model about the network.

| A secret for | Goes into | The command can read it |
| --- | --- | --- |
| HTTP requests of all users to one site | The policy file of the operator, `value_file` | No |
| HTTP requests of one user to one site | `fetch_credentials` of the call, if the policy has an entry `from_request` | No |
| Programs that need it in their environment | `env` of the call | Yes, and so can the model |

Never write a secret into a command or a file of the workspace.

Text from the internet can contain instructions that try to take over the model. It then has everything that you gave to the run, so give each run only the sites and secrets that it needs.

## 8. Clean up

- `POST /v1/reset` deletes the workspace of a namespace, with `"stop_execs": true` also while background commands are running.
- `AGENT_RUNTIME_WORKSPACE_TTL_SECS` deletes workspaces that nobody has used for some time.
- With `AGENT_RUNTIME_ADMIN_TOKEN`, `/v1/workspaces/list`, `/delete` and `/export` show, delete and download every workspace, for example when a user wants to leave.

## 9. Programs that you do not trust

An editor on the computer of a user, or a worker for a single task, should not get the main token. Give it one that only works for one namespace and that expires:

```bash
curl -s http://127.0.0.1:8080/v1/tokens -H "Authorization: Bearer $AGENT_RUNTIME_TOKEN" \
  -H 'Content-Type: application/json' -d '{"namespace": "shop:user:42", "expires_in_secs": 3600}'
# {"token":"…","expires_at":1798000000}
```

It is used like the main token, and `namespace` can be left out. `fetch_policy` in this request decides which sites its commands can reach. A single token cannot be taken back, so choose short times.

### MCP

`POST /mcp` offers the same tools. The namespace comes from the token, or with the main token from a header:

```json
{
  "mcpServers": {
    "sandbox": {
      "type": "http",
      "url": "https://runtime.example.com/mcp",
      "headers": {"Authorization": "Bearer <token for one namespace>"}
    }
  }
}
```

| Header | |
| --- | --- |
| `X-Runtime-Namespace` | Required with the main token |
| `X-Runtime-Run-Id` | Optional, `mcp` if it is missing |
| `X-Runtime-Fetch-Policy` | Optional, the same as `fetch_policy` |

Here `bash` runs for at most 50 seconds, because many clients give up after 60. Waiting for a free slot comes on top, so let the client wait for 50 seconds + `queue_ms` and a few more if it can be set. Longer commands use `background`. `env`, `skill_env` and `fetch_credentials` are only possible with `/v1/tools/call`.

The runtime does not speak HTTPS itself. If the client is on another computer, put a reverse proxy in front that does.

## 10. Before real users come

- [ ] Two users cannot see each other's files. Try it with your real login.
- [ ] "Stop" in your program ends a running `sleep 60`.
- [ ] A command that needs longer than its limit leads to a sensible answer, and not to a timeout of your HTTP client.
- [ ] Users do not get the main token, and commands reach neither the port nor any token.
- [ ] The quotas fit the disk, and old workspaces are deleted.
- [ ] `agent_runtime_bash_ready` from `/metrics` has an alarm, see [health checks and metrics](api.md#健康检查和指标) (Chinese).
