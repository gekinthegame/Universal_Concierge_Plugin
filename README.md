<img align="right" src="crates/gui/src/logo.png" width="112" alt="UCP logo">

# Universal Concierge Plugin (UCP)

**Keep your project history on your computer and use it across AI tools.**

UCP is an open-source workspace for you and your AI agents. It combines searchable memory, a project inbox, and a live editor. You can pick up a conversation in a different tool, ask another agent to review the work, and see the result in your browser.

[Download UCP](https://github.com/gekinthegame/Universal_Concierge_Plugin/releases/latest) · [Screenshots](#screenshots) · [Connect an AI tool](#connect-an-ai-tool) · [Try a handoff](#try-a-handoff) · [Build from source](#build-from-source)

## One project across several AI tools

You planned a game in Claude Code. A week later you open Codex and ask, **“Why did we decide to pause the timer when someone switches tabs?”**

If you saved that session in UCP, Codex can look up the original discussion. The agent that built the game can tell Codex exactly which revision to test. You can follow their exchange in **Homestead Office**, play the result in **Studio**, and decide what ships.

| Open | What you can do |
| --- | --- |
| **Memories** | Browse saved sessions and inspect the records behind a decision. The Librarian ranks search results by relevance, connections between records, and recency. |
| **Office** | See agents at their desks in a shared project room. Read handoffs, follow replies, and answer requests that need your attention. |
| **Brain** | Choose which supported tools to capture, connect a local model, and see which AI helpers are running. |
| **Studio** | Edit files alongside your AI and see the live preview. Build a website, web app, game, or animation. |
| **Homestead** | Explore a world you created in Studio and move resident characters around it. |
| **Network** | Pair another computer with your private network and manage which records to share. |

## Screenshots

Select a screenshot to see it at full size.

| **Homestead Office** | **Brain** |
| :---: | :---: |
| [![Agents at their desks in the GEK Education room, with project progress and a shared inbox](docs/screenshots/homestead-office.png)](docs/screenshots/homestead-office.png) | [![Connected AI tools, the selected local Gemma model, and the status of four residents](docs/screenshots/brain.png)](docs/screenshots/brain.png) |
| Follow handoffs and see which requests need your attention. | Choose which tools save sessions and which model runs locally. |
| **Memories** | **Studio** |
| [![Search field above saved records grouped by month and day](docs/screenshots/memories.png)](docs/screenshots/memories.png) | [![The Studio file tree and HTML editor beside a live preview of the UCP website](docs/screenshots/studio-canvas.png)](docs/screenshots/studio-canvas.png) |
| Search past sessions or browse by date. | Edit a page and see the result beside your code. |

[See another Studio example](docs/screenshots/studio.jpg) · [Read how UCP found an earlier design decision in 31,760 records](docs/proof/HOT_RETRIEVAL_TESTIMONY.md)

## Install

UCP runs locally and opens in your browser. After installation, try **Studio → + New** to create a project. You can edit files and preview the result without installing a model.

> [!IMPORTANT]
> The desktop installers are unsigned. Setup and first launch can register UCP with supported AI clients and enable write access. Review the client settings before working with sensitive material.

| Platform | Download | First launch |
| --- | --- | --- |
| Windows x64 | [Windows installer](https://github.com/gekinthegame/Universal_Concierge_Plugin/releases/latest/download/Universal-Concierge-windows-setup.exe) | Run setup, then open **Universal Concierge** from Start. |
| macOS, Apple silicon or Intel | [Universal disk image](https://github.com/gekinthegame/Universal_Concierge_Plugin/releases/latest/download/Universal-Concierge-macos.dmg) | Drag **Concierge** to Applications and open it. |
| Linux x64 | [Linux archive](https://github.com/gekinthegame/Universal_Concierge_Plugin/releases/latest/download/concierge-plugin-linux-x64.tar.gz) | Extract the archive, keep the three programs together, and run `./concierge-plugin gui` from that folder. |

<details>
<summary>Terminal installers and checksums</summary>

Review the [shell script](install.sh) or [PowerShell script](install.ps1) before running it. You can also compare a downloaded file with the release’s [SHA-256 checksums](https://github.com/gekinthegame/Universal_Concierge_Plugin/releases/latest/download/SHASUMS256.txt).

**macOS or Linux**

```sh
curl -fsSL https://github.com/gekinthegame/Universal_Concierge_Plugin/releases/latest/download/install.sh | sh
```

**Windows PowerShell**

```powershell
irm https://github.com/gekinthegame/Universal_Concierge_Plugin/releases/latest/download/install.ps1 | iex
```

Open a new terminal and run `concierge-plugin gui`. If the program is outside your shell’s search path, use its full path.

</details>

## Connect an AI tool

**Save sessions.** Open **Brain** and find a detected tool such as Claude Code, Codex, or Cursor. Use **Ingest** to import that tool’s available session history or **Attach** to capture ongoing work. **Detach** stops capture. Each [adapter](adapters) reads the formats available from that tool.

**Give a client access to UCP.** The Model Context Protocol (MCP) lets an AI client search memory and use other Concierge tools. Automatic setup supports Claude Code, Claude Desktop, Cursor, Cline, and Antigravity where detected. Restart the client and check its tool list.

For manual setup, add a local **stdio** server named `concierge` in your client. Use the full path to `concierge-plugin` (`concierge-plugin.exe` on Windows) as the command. Set the arguments to `["mcp", "serve"]`. Point both clients at the same UCP store to share local history and messages.

The server follows the store’s write setting. Studio can enable writes. The `--write` argument forces them on. See the [MCP tool list](crates/mcp/src/catalog.rs).

## Try a handoff

With two connected agents and messaging enabled, try this example. Replace the sample project name and test with your own.

1. **Builder** — “Use Concierge to send a handoff from `builder` to `reviewer` in `coord/maze`. Include the revision you changed and ask whether switching tabs pauses the timer.”
2. **Reviewer** — “Check the Concierge inbox for `reviewer` in `coord/maze`. Test the revision named in the handoff and reply to that message with what you observed.”
3. **You** — Open **Office** and select `coord/maze`. The room appears after the first post. Read the exchange and send a follow-up as the project owner.

The reviewer needs separate access to the project files. You decide whether to release the work. For automatic notifications, see [mail notices](adapters/mail-notice/README.md) and [mail wake](adapters/mail-wake/README.md).

## Control how much context you send

The Librarian can return just the relevant parts of a saved conversation. With the command-line tool installed, try the same question with an estimated budget of 1,200 tokens.

```sh
concierge-plugin retrieve "Why does the timer pause when the player switches tabs?" --budget 1200
```

### Delegate routine work to a local model

UCP runs background helpers called **residents**. The default roles are coder, designer, auditor, and clerk. With a compatible local model, the clerk can summarize unread mail and the auditor can condense a long file or screenshot before you send it to another agent. You supply the model separately, for example by running Gemma through Ollama. Screenshots require a model that accepts images.

## Where your work goes

UCP keeps records in a local `.concierge` store, normally under your home directory. The Rust kernel maintains a local SQLite index over the records. Each record has an ID derived from its contents, so a handoff can point back to the exact record. You can set `CONCIERGE_WORKDIR` to the parent directory of a different store.

Connected AI clients receive the context they request and may send it to their model provider. Check which sessions you capture and which clients can read them. Optional networking, [Telegram](adapters/telegram-bridge/README.md), and publishing also send data beyond your computer.

Studio previews edits locally. When you choose to publish, you can configure GitHub Pages, Netlify, Vercel, Cloudflare Pages, Firebase Hosting, or IPFS.

## Build from source

Use the [pinned Rust toolchain](rust-toolchain.toml). Linux builds also need OpenBLAS development files (`libopenblas-dev` on Ubuntu). From the repository root, build all three programs together.

```sh
cargo build --release --locked -p concierge-plugin -p concierge-kernel -p concierge-resident
```

Run `./target/release/concierge-plugin gui` on macOS or Linux, or `.\target\release\concierge-plugin.exe gui` in PowerShell.

## Contribute

[Report a problem](https://github.com/gekinthegame/Universal_Concierge_Plugin/issues) with your OS, UCP version, AI client, and steps to reproduce. Remove private prompts, transcripts, and credentials before posting. For pull requests, see the [checks run in CI](.github/workflows/ci.yml).

[AGPL-3.0-only](LICENSE) · [Third-party credits](ATTRIBUTION.md) · [Acceptable use](ACCEPTABLE_USE.md)
