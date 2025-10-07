# Work Chat CLI PoC

This project is a proof-of-concept command-line interface for interacting with OpenAI's Chat Completions API. It keeps the ongoing conversation in memory so you can carry on iterative exchanges during a session, giving us a foundation for later adding named conversation threads and history persistence.

## Prerequisites
- Rust toolchain (1.75 or newer)
- An OpenAI API key available as the environment variable `OPENAI_API_KEY`

Optional environment variables:
- `OPENAI_MODEL` — defaults to `gpt-4o-mini`
- `OPENAI_BASE_URL` — override the API endpoint (useful for proxies or Azure OpenAI)
- `OPENAI_SYSTEM_PROMPT` — seed message to prime the assistant's behaviour

## Run
```bash
OPENAI_API_KEY=sk-your-key-here cargo run
```

Once the program starts, type messages at the `you>` prompt. Use `/exit` or `/quit` to end the session. The CLI streams each assistant reply token-by-token and keeps the dialogue context until you close the program.

If the API returns an error, the message you just entered is discarded so you can retry after adjusting configuration.

## Chat Commands
- `/new` — start a fresh conversation with a new short ID.
- `/chats` — list existing conversations and switch between them.
- `/mcp` — manage remote MCP servers (list/connect/disconnect/tools/call).
- `/mcp tools <server> [cursor]` — list tools exposed by the MCP server; required parameters are marked with `*`.
- `/mcp call <server> <tool> [json]` — invoke a tool with optional JSON arguments (defaults to `{}`).
- `/help` — print the command summary shown above.

## Remote MCP Support
If you have remote MCP servers available, define them in `~/.tkai/mcp.json`:

```json
{
  "mcpServers": {
    "context7": {
      "command": "npx",
      "args": ["-y", "@upstash/context7-mcp", "--api-key", "YOUR_API_KEY"]
    }
  }
}
```

The CLI reads this file at startup, launches each configured MCP server, runs the JSON-RPC handshake (`initialize` → `notifications/initialized`), and keeps the session open so you can list or call tools. Missing or malformed configuration disables MCP features and prints a notice. While running, use `/mcp list`, `/mcp connect <name>`, `/mcp disconnect <name>`, `/mcp tools <name>`, and `/mcp call <name> <tool>` to control servers.

If the user's prompt already contains values that satisfy a tool's required parameters (for example, a URL for a `url` field), the CLI will attempt to auto-invoke that MCP tool and append the result to the chat. If auto-execution is not possible, fall back to `/mcp call`.
