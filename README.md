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
- `/mcp` — manage remote MCP servers (list/connect/disconnect).
- `/help` — print the command summary shown above.

## Remote MCP Support
If you have remote MCP servers available, define them in `~/.tkai/mcp.json`:

```json
{
  "mcpServers": {
    "context7": {
      "command": "npx",
      "args": ["-y", "@upstash/context7-mcp", "--api-key", "YOUR_API_KEY"]
    },
    "figma": {
      "url": "http://127.0.0.1:3845/mcp"
    }
  }
}
```

The CLI reads this file at startup and attempts to launch every configured MCP server automatically. Command/args entries spawn local binaries, while `url` entries connect to remote SSE MCP endpoints. Missing or malformed configuration disables MCP features and prints a notice. While running, use `/mcp list`, `/mcp connect <name>`, and `/mcp disconnect <name>` to control servers.
