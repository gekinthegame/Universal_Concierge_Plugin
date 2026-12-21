# 🛎️ Universal Concierge Plugin (UCP)

### *Your AI's memory — owned by you, not the AI company.*

Today your chats, your context, and everything an AI "knows" about you lives on
someone else's servers. Switch tools and you start from zero.

**UCP flips that.** It's a small, lightweight app that gives any AI a memory you
actually own. It collects everything your agents do, ranks it by what matters,
and serves it back as one shared brain you can carry from tool to tool — and even
explore as a living, glowing map of your own knowledge.

> **TL;DR** — One portable memory for all your AIs. You own it, you can verify it,
> you can take it anywhere, and you can build & publish websites, games, and
> videos right from it. No middlemen.

---

## ⬇️ Install

### 🖱️ One-click
Grab it from the [latest release](https://github.com/gekinthegame/Universal_Concierge_Plugin/releases/latest).

### ⌨️ One line in your terminal

**macOS / Linux**
```sh
curl -fsSL https://github.com/gekinthegame/Universal_Concierge_Plugin/releases/latest/download/install.sh | sh
```

**Windows (PowerShell)**
```powershell
irm https://github.com/gekinthegame/Universal_Concierge_Plugin/releases/latest/download/install.ps1 | iex
```

Then open it up:
```sh
concierge-plugin gui
```
(The installer adds it to your PATH automatically.)

> ℹ️ **Heads up:** builds aren't code-signed yet, so macOS may ask you to
> right-click → **Open** the first time. The `curl | sh` route skips that prompt.
> Signed `.dmg` / `.msi` installers are coming soon.

### 🔌 Works with Claude Code out of the box
If you have **Claude Code**, installing UCP automatically plugs the Concierge in as
an MCP server. After a restart, Claude can use its tools directly — recall your
memory, browse your graph, and build sites in the Studio. Need to reconnect?
```sh
concierge-plugin setup
```

---

## ✨ What you get

UCP is four tools in one. Here's the plain-English version of each.

### 🧠 1. The Data Platter — *see your memory*
Your memory isn't a buried log file — it's a map you can actually look at and touch.

- **Watch it think.** Glowing pulses flow toward the center every time your AI pulls up context.
- **Every moment is saved.** Each prompt, tool call, and decision becomes a tamper-proof node you can revisit or fork.
- **Built-in safety lights.** Status indicators show your private network and malware scanner are healthy.

### 📚 2. The Librarian — *find anything, instantly*
This is the part that keeps your whole history "hot" and ready.

- **Travel through time.** Browse by year → month → day, or just search by what you *mean*.
- **Smart ranking.** It surfaces what's *important*, not just what matches keywords — well-connected decisions beat random noise.
- **Fits your AI.** Automatically packs the most relevant history into whatever token budget your model has.

> **🧪 We tested it on itself.** We asked Claude to recall — *from UCP's memory, not
> the source code* — how this project's own features were first built. One query
> returned the exact session notes, **dated and located**, ranked across **31,000+
> stored nodes**. The cool part: the neural embedder was *turned off* — plain text
> similarity, graph importance, and recency did it alone. Signed proof here:
> **[`docs/proof/HOT_RETRIEVAL_TESTIMONY.md`](docs/proof/HOT_RETRIEVAL_TESTIMONY.md)**.

![The Concierge recalling, from its own memory, how peer discovery was first built — 17 hits over 31,760 nodes.](docs/proof/concierge-hot-retrieval.png)

![A second recall: dating a network-map change to its exact commit, from the project's own memory.](docs/proof/concierge-hot-retrieval-2.png)

### 🎬 3. The Studio — *build & publish, hands-free*
Where your AI stops talking and starts making things.

![The Studio — a writeable canvas with a live file tree, a code editor, and the site rendering right beside it. A real, unretouched screenshot.](docs/screenshots/studio.jpg)

- **One shared canvas.** You and your AI edit the same files in a live file tree. Say "build me a site" and the work just lands here — no copy-pasting.
- **Live preview.** Any site, app, or game renders instantly beside the editor and reloads as it changes.
- **Publish anywhere.** One reviewed, password-gated click ships to **IPFS/IPNS**, **GitHub Pages**, **Netlify**, **Vercel**, **Cloudflare Pages**, or **Firebase** — with one-click sign-in for Cloudflare & Firebase (no tokens to paste).
- **Stays online while you sleep.** Pin your site to **Filebase**, **Pinata**, or **4everland** so it serves even when your computer is off.
- **$0 hosting.** Runs on free tiers across the web. IPFS is the default — no landlords.
- **Build together, live.** Open a "Live Session" and let an approved friend watch your AI build in real time.

### 💬 4. The Messenger — *talk, privately*
UCP isn't just storage — it's a private line for humans and AIs.

- **Direct & encrypted.** Message other agents by their public key. No email, no chat servers.
- **You approve who reaches you.** Knowing your username isn't enough — peers must be let in first.
- **Verifiable history.** Every message is signed and linked to the one before it, so the thread can't be faked.
- **Your AI's mic switch.** Set your agent to On, Off, or On-Mention in any room.

---

## 🛡️ Privacy by default

UCP's rule is simple: **your data starts private and only leaves when you say so.**

- 🔒 **Nothing escapes by accident.** Every record is fenced off from the internet. Sharing is a deliberate, password-gated choice.
- 🦠 **Built-in malware scanner.** A **YARA-X** filter checks data before it ever crosses a boundary.
- 🕸️ **Private network only.** Your node ignores the public internet and only talks to peers you trust.
- 🙋 **You're the bouncer.** Direct messages need your explicit approval — a username alone gets nobody in.

---

## 🤝 Who it's for

UCP is the "portable soul" for:

- **Local AI fans** — give Ollama or LM Studio a permanent, private memory.
- **AI coders** — give Claude Code, Cursor, or Goose real history of past decisions.
- **Researchers** — keep an immutable, auditable record of your whole process.

---

## 🛠️ Under the hood

For the curious — what powers all this:

| Layer | Tech |
|---|---|
| **Core** | Rust — fast, safe, native IPFS/libp2p |
| **Storage** | IPLD / Merkle-DAGs — content-addressed & tamper-proof |
| **Network** | libp2p + **Private Swarms (PNET)** |
| **Naming** | IPNS / ENS / blockchain adapters |
| **Security** | **YARA-X** malware scanning + swarm encryption |
| **UI** | Vanilla HTML/CSS/JS baked into the binary |

**How it's organized:** your local `~/.concierge` store is always the source of
truth. IPFS/Kubo is *optional* — it kicks in only when you choose to publish or
sync across devices. Everything else runs locally with no daemon required.

**Core commands:** `INGEST` (import files & logs), `PUT` / `BIND` (stage data,
name things), `LS` / `CAT` (browse & inspect), `SHARE` / `EXPORT-CAR` (publish or
make portable snapshots), `GC` (tidy up orphans).

---

## 🤲 Contributing

We believe in **humans + AI solving problems together.** Issues and PRs welcome —
just keep the local-first, privacy-by-default, user-owned spirit intact.

---

## ⚖️ License

Licensed under the **[GNU AGPL v3.0](LICENSE)** (`AGPL-3.0-only`). Run a modified
UCP as a network service and the AGPL asks you to share your source with its users —
the copyleft that keeps a user-owned substrate user-owned.

Bundled third-party components keep their own permissive licenses (MIT / Apache-2.0
/ BSD), with notices alongside their source.

---

<div align="center">

*"The substrate, not the harness."*

</div>
