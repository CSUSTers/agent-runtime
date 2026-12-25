"""A complete agent loop with the tools of agent-runtime. It needs only the standard library.

A script stands in for the model, so it runs without an API key:

    AGENT_RUNTIME_TOKEN=... python3 agent.py
"""

import json
import os
import time
import urllib.error
import urllib.request

URL = os.environ.get("AGENT_RUNTIME_URL", "http://127.0.0.1:8080")
TOKEN = os.environ["AGENT_RUNTIME_TOKEN"]


def runtime(path, body=None, timeout=10):
    """Sends a request, and repeats it only if the runtime says that this can help."""
    data = None if body is None else json.dumps(body).encode()
    headers = {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}
    for attempts_left in (3, 2, 1, 0):
        try:
            request = urllib.request.Request(URL + path, data, headers)
            with urllib.request.urlopen(request, timeout=timeout) as response:
                return json.load(response)
        except urllib.error.HTTPError as response:
            error = json.load(response)
            if not error["retryable"] or not attempts_left:
                raise RuntimeError(f"{path}: {error['code']}: {error['error']}") from None
            time.sleep(int(response.headers["Retry-After"]))


def model(messages, tools):
    """Put the request to your model API here. It gets the conversation and the tools, and its
    answer is a text or tool calls."""
    script = [
        ("write", {"path": "numbers.txt", "content": "17\n25\n"}),
        ("read", {"path": "number.txt"}),  # A mistake: the model sees the error and goes on.
        ("bash", {"command": "awk '{ sum += $1 } END { print sum }' numbers.txt"}),
    ]
    step = sum(message["role"] == "assistant" for message in messages)
    if step == len(script):
        return {"text": f"The sum is {messages[-1]['content'].strip()}.", "tool_calls": []}
    name, arguments = script[step]
    return {"text": "", "tool_calls": [{"id": f"call-{step}", "name": name, "arguments": arguments}]}


def run_agent(task, namespace, run_id):
    tools = runtime("/v1/tools")["tools"]
    commands = runtime("/v1/capabilities")["commands"]
    # A command can wait in a queue before it runs, and `bash_output` can wait for 30 seconds.
    timeout = max((commands["queue_ms"] + commands["timeout_ms"]) / 1000 + 10, 35)
    messages = [{"role": "user", "content": task}]
    while True:
        answer = model(messages, tools)
        messages.append({"role": "assistant", **answer})
        if not answer["tool_calls"]:
            return answer["text"]
        for call in answer["tool_calls"]:
            request = {
                "namespace": namespace,
                "run_id": run_id,
                "name": call["name"],
                "arguments": call["arguments"],
            }
            result = runtime("/v1/tools/call", request, timeout)
            print(f"{call['name']}: {result['text']}")
            messages.append(
                {
                    "role": "tool",
                    "id": call["id"],
                    "content": result["text"],
                    "is_error": result["is_error"],
                }
            )


if __name__ == "__main__":
    # The namespace decides whose files the model sees. Derive it from an identity that your program
    # has checked, never from the model or a text of the user.
    print(run_agent("Add the numbers.", namespace="example:user-1", run_id="example-run"))
