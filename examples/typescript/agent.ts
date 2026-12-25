// A complete agent loop with the tools of agent-runtime. It needs only Node.js 22.18 or newer.
//
// A script stands in for the model, so it runs without an API key:
//
//     AGENT_RUNTIME_TOKEN=... node agent.ts

import { setTimeout as sleep } from "node:timers/promises";

const URL_BASE = process.env.AGENT_RUNTIME_URL ?? "http://127.0.0.1:8080";
const TOKEN = process.env.AGENT_RUNTIME_TOKEN;

type ToolCall = { id: string; name: string; arguments: object };
type Answer = { text: string; toolCalls: ToolCall[] };
type Message = {
  role: string;
  content: string;
  toolCalls?: ToolCall[];
  isError?: boolean;
  id?: string;
};

/** Sends a request, and repeats it only if the runtime says that this can help. */
async function runtime(path: string, body?: object, timeoutMs = 10_000): Promise<any> {
  for (let attemptsLeft = 3; ; attemptsLeft--) {
    const response = await fetch(URL_BASE + path, {
      method: body ? "POST" : "GET",
      headers: { Authorization: `Bearer ${TOKEN}`, "Content-Type": "application/json" },
      body: body && JSON.stringify(body),
      signal: AbortSignal.timeout(timeoutMs),
    });
    const answer = await response.json();
    if (response.ok) return answer;
    if (!answer.retryable || attemptsLeft === 0) {
      throw new Error(`${path}: ${answer.code}: ${answer.error}`);
    }
    await sleep(Number(response.headers.get("Retry-After")) * 1000);
  }
}

/** Put the request to your model API here. It gets the conversation and the tools, and its answer is
 * a text or tool calls. */
async function model(messages: Message[], tools: object[]): Promise<Answer> {
  const script: [string, object][] = [
    ["write", { path: "numbers.txt", content: "17\n25\n" }],
    ["read", { path: "number.txt" }], // A mistake: the model sees the error and goes on.
    ["bash", { command: "awk '{ sum += $1 } END { print sum }' numbers.txt" }],
  ];
  const step = messages.filter((message) => message.role === "assistant").length;
  if (step === script.length) {
    return { text: `The sum is ${messages.at(-1)!.content.trim()}.`, toolCalls: [] };
  }
  const [name, args] = script[step];
  return { text: "", toolCalls: [{ id: `call-${step}`, name, arguments: args }] };
}

async function runAgent(task: string, namespace: string, runId: string): Promise<string> {
  const { tools } = await runtime("/v1/tools");
  const { commands } = await runtime("/v1/capabilities");
  // A command can wait in a queue before it runs, and `bash_output` can wait for 30 seconds.
  const timeoutMs = Math.max(commands.queue_ms + commands.timeout_ms + 10_000, 35_000);
  const messages: Message[] = [{ role: "user", content: task }];
  while (true) {
    const answer = await model(messages, tools);
    messages.push({ role: "assistant", content: answer.text, toolCalls: answer.toolCalls });
    if (answer.toolCalls.length === 0) return answer.text;
    for (const call of answer.toolCalls) {
      const result = await runtime(
        "/v1/tools/call",
        { namespace, run_id: runId, name: call.name, arguments: call.arguments },
        timeoutMs,
      );
      console.log(`${call.name}: ${result.text}`);
      messages.push({ role: "tool", id: call.id, content: result.text, isError: result.is_error });
    }
  }
}

// The namespace decides whose files the model sees. Derive it from an identity that your program has
// checked, never from the model or a text of the user.
console.log(await runAgent("Add the numbers.", "example:user-1", "example-run"));
