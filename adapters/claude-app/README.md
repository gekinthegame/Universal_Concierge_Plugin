# 🔌 Claude App (Claude Desktop) UCP Adapter

This adapter connects the official **Claude Desktop Application** to the **Universal Concierge Plugin (UCP)** memory substrate.

---

## 🎯 Features

1. **Automatic MCP Registration**: Registers UCP as a Model Context Protocol (MCP) server in `claude_desktop_config.json`.
2. **Session Transcript Ingestion**: Discovers and ingests Claude Desktop chat histories (`history.json`, `conversations.json`, exported JSON sessions).
3. **Reasoning & Tool Call Preservation**: Translates thinking blocks, tool requests, and execution results into canonical UCP envelopes.
4. **Privacy-Preserving & Local-First**: No external API keys required; reads local transcripts on-disk.

---

## 📍 Config & Transcript Locations

- **macOS**: `~/Library/Application Support/Claude/claude_desktop_config.json`
- **Windows**: `%APPDATA%\Claude\claude_desktop_config.json`
- **Linux**: `~/.config/Claude/claude_desktop_config.json`

---

## 🚀 Setup & Usage

### 1. Automatic One-Click Setup
Run from the UCP CLI:
```sh
concierge-plugin claude-app setup
```
or via the UCP GUI desktop adapter panel.

### 2. Manual Config Insertion
Add the following to your `claude_desktop_config.json`:
```json
{
  "mcpServers": {
    "concierge": {
      "command": "concierge-plugin",
      "args": ["mcp", "serve", "--write"]
    }
  }
}
```

### 3. Translate Transcripts via CLI
```sh
python3 adapters/claude-app/translate.py ~/.config/Claude/history.json | concierge-plugin ingest -
```
