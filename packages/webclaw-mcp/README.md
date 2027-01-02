# @webclaw/mcp

**Clean web access for AI agents, over MCP.** Turn any URL into markdown, JSON, or LLM-ready context — including pages that block bots or need JavaScript — straight from Claude, Cursor, and any MCP client.

Zero-install launcher for the [webclaw](https://webclaw.io) MCP server. `npx @webclaw/mcp` downloads a prebuilt `webclaw-mcp` binary once (verified against SHA-256 checksums shipped inside the npm package, and checked again on every start), caches it, and runs it as an MCP stdio server. No Rust build, no global install. It runs on your machine; the hosted webclaw cloud is used only for the tools that need it, and only when you set `WEBCLAW_API_KEY`.

## Add to your MCP client

Point any stdio MCP client at the npx command — Claude Desktop, Cursor, Windsurf, Antigravity (`mcpServers` JSON):

```json
{
  "mcpServers": {
    "webclaw": {
      "command": "npx",
      "args": ["-y", "@webclaw/mcp"]
    }
  }
}
```

Add a key to unlock the cloud-backed tools (bot-protection bypass, JS rendering, web search, research):

```json
{
  "mcpServers": {
    "webclaw": {
      "command": "npx",
      "args": ["-y", "@webclaw/mcp"],
      "env": { "WEBCLAW_API_KEY": "wc_your_key" }
    }
  }
}
```

Claude Code:

```bash
claude mcp add webclaw -- npx -y @webclaw/mcp
```

Or run `npx create-webclaw` to auto-detect your AI tools and write their configs for you.

## Tools (14)

scrape, select, screenshot, crawl, map, batch, extract, summarize, diff, brand, search, research, research_status, usage.

- **No key needed:** scrape, select, crawl, map, batch, diff, brand.
- **Needs an LLM** (local Ollama or a provider key): extract, summarize.
- **Needs a `browser` build:** screenshot.
- **Needs `WEBCLAW_API_KEY`:** research, research_status, usage (the account's credit balance), and search when `SERPER_API_KEY` is unset — plus automatic bot-protection bypass and JS rendering for the fetch tools.

Get a key at [webclaw.io](https://webclaw.io).

## Environment

| Variable | Purpose |
|---|---|
| `WEBCLAW_API_KEY` | Enables cloud-backed tools (optional). |
| `WEBCLAW_CLOUD_CREDIT_CAP` | The most cloud credits the server may spend until it restarts. `0` turns cloud fallback off; unset means no cap. |
| `WEBCLAW_MCP_BIN` | Absolute path to a `webclaw-mcp` binary; skips the download. |
| `WEBCLAW_MCP_VERSION` | Release tag to install (default: the pinned release). |
| `WEBCLAW_MCP_CACHE` | Cache directory (default: `~/.cache/webclaw`). |

## Links

- **Docs:** [webclaw.io/docs/mcp](https://webclaw.io/docs/mcp)
- **Source** (CLI, REST API, SDKs, extraction engine): [github.com/0xMassi/webclaw](https://github.com/0xMassi/webclaw)
- **Hosted API & keys:** [webclaw.io](https://webclaw.io)

## License

AGPL-3.0-only
