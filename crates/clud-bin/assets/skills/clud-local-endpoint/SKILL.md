---
name: clud-local-endpoint
description: Connect clud to a raw local model endpoint (llama.cpp llama-server, vLLM, Ollama, or any server that speaks the Anthropic Messages API), prove the endpoint works, and serve a GGUF model on a local GPU. Use when asked to run clud on a local or self-hosted model, point it at a localhost or LAN base URL, or debug such a connection.
triggers:
  - When running clud against a local or self-hosted model instead of a cloud provider
  - When connecting clud to a raw base URL such as http://127.0.0.1:8000
  - When serving a GGUF or other quantized model on a local GPU for an agent
  - When a local endpoint answers curl but fails inside an agent session
---
<!-- managed-by: clud -->

# Connect clud to a raw local endpoint

clud has no local `--provider`. The native Claude route passes an ambient
`ANTHROPIC_BASE_URL` through to Claude Code, so any server that implements
`POST /v1/messages` with streaming and tool calls can back a session.

Work in this order: find the server, probe it, then launch. A server that
fails the probe will fail in the session with a less useful error.

## 1. Find or start the server

Ask the endpoint what it serves before starting anything:

```bash
curl -fsS -m 5 http://127.0.0.1:8000/v1/models | jq -r '.data[].id'
```

The `id` is the model name to use below. If it contains `/`, give the server
an alias (`--alias` in llama.cpp, `--served-model-name` in vLLM).

| Server | Use it for | Notes |
|---|---|---|
| llama.cpp `llama-server` | GGUF | Native `/v1/messages`; tool calls need `--jinja` |
| vLLM | FP8, NVFP4, AWQ, GPTQ | Needs `--enable-auto-tool-choice` and the model's `--tool-call-parser` |
| Ollama | Quick GGUF trials | Set the context length explicitly |

To serve a GGUF with Docker on one GPU:

```bash
docker run -d --name local-llm --device nvidia.com/gpu=1 \
  -p 127.0.0.1:8000:8080 -v "$MODELS:/models:ro" \
  ghcr.io/ggml-org/llama.cpp:server-cuda \
  -m /models/MODEL.gguf --alias local --host 0.0.0.0 --port 8080 \
  -ngl 999 -c 262144 --jinja
```

- Pick the GPU with `nvidia-smi -L`. `--device nvidia.com/gpu=N` needs CDI;
  otherwise use `--gpus device=N`.
- For a split GGUF, pass the `-00001-of-` file and keep the parts together.
- Weights plus context must fit in free VRAM. Lower `-c` before choosing a
  smaller quant.
- `/health` returns 503 while weights load. Wait with one bounded call:
  `curl -fsS --retry 150 --retry-delay 2 --retry-max-time 300 --retry-all-errors URL/health`.

These servers have no authentication by default. Publish on `127.0.0.1`; a
bare `-p 8000:8080` exposes the model to the whole network. For a server on
another machine, use an SSH tunnel (`ssh -N -L 8000:127.0.0.1:8000 HOST`).

## 2. Probe it

A plain reply is not enough: an agent depends on tool calls. Require
`stop_reason` to be `tool_use` with the right argument:

```bash
curl -sS -m 60 http://127.0.0.1:8000/v1/messages \
  -H 'content-type: application/json' -H 'anthropic-version: 2023-06-01' -d '{
  "model": "local", "max_tokens": 2000,
  "tools": [{"name": "read_file", "description": "Read a file from disk",
    "input_schema": {"type": "object", "properties": {"path": {"type": "string"}},
    "required": ["path"]}}],
  "messages": [{"role": "user", "content": "Use read_file to read /etc/hostname."}]
}' | jq '{stop_reason, content}'
```

Repeat with `"stream": true` and check for `input_json_delta` and
`message_stop` events. Then send the `tool_use` block back with a matching
`tool_result` and check that the reply uses the result.

## 3. Launch clud

Set the variables for one process, in a wrapper script or inline. Exporting
them from a shell profile would redirect every ordinary Claude session too.

```bash
env -u ANTHROPIC_API_KEY ENABLE_TOOL_SEARCH=false \
  ANTHROPIC_BASE_URL=http://127.0.0.1:8000 ANTHROPIC_AUTH_TOKEN=local \
  ANTHROPIC_DEFAULT_OPUS_MODEL=local ANTHROPIC_DEFAULT_SONNET_MODEL=local \
  ANTHROPIC_DEFAULT_HAIKU_MODEL=local ANTHROPIC_DEFAULT_FABLE_MODEL=local \
  CLAUDE_CODE_SUBAGENT_MODEL=local \
  clud --claude --model local
```

- Use the base URL without `/v1`; Claude Code appends the path.
- `ANTHROPIC_AUTH_TOKEN` can be any placeholder for a server without auth. Set
  it anyway, so a real credential is never sent to the local server. Use
  `/clud-secret` when the server needs a real key.
- Keep `ENABLE_TOOL_SEARCH=false`. Tool search returns `tool_reference` blocks,
  which local chat templates may reject. The cost is a longer first prompt,
  because every tool schema is sent.
- Map every model slot. An unmapped one asks the server for a Claude model ID.
- Keep `--claude`: other provider routes replace `ANTHROPIC_BASE_URL`.

Finish with a real task in a scratch directory: a file with a bug and a test
that fails. Pass only if the file was edited, the test passes when you rerun it
yourself and the server log has no 500s. Include a subagent, since it exercises
parallel requests and tool search.

```bash
clud --claude --model local -p 'Use a subagent to run the test, then fix the bug and run it again.'
```

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| `unrecognized_model` on startup | Claude Code does not know the local name. Harmless if the session answers |
| Session hangs and the server logs 500 `Unexpected content part type tool_reference` | Tool search is on and Claude Code is retrying. Set `ENABLE_TOOL_SEARCH=false` |
| Tool call arrives as plain text | Wrong or missing tool parser: `--jinja` (llama.cpp) or `--tool-call-parser` (vLLM) |
| 404 on `/v1/messages` | The server only speaks the OpenAI API. Upgrade it or put a translating gateway in front |
| 404 for a `claude-*` model | A model slot is not mapped; see step 3 |
| Context overflow in long sessions | Claude Code assumes about 200k tokens. Serve at least that, or set `CLAUDE_CODE_AUTO_COMPACT_WINDOW` below the served size |
| Empty reply, `max_tokens` reached | Thinking used the budget. Raise `max_tokens` or lower the reasoning effort |
| Every turn reprocesses the whole prompt | Prefix caching is being defeated. Upgrade vLLM past 0.17.1 |
| WebSearch returns 400 | It is an Anthropic server-side tool. Use an MCP search server |
| `docker pull` from ghcr.io keeps resetting | Compare `curl -4` and `curl -6` on `https://ghcr.io/v2/`; a broken IPv6 path fails while IPv4 works |

If a failure turns out to be a clud bug, fix it RED -> GREEN: add a test that
reproduces it, watch it fail, then fix the code.

Report the model, quant, server version, context size, tokens per second and
VRAM you measured, and say which steps you did not run.
