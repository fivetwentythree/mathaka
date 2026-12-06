<p align="center">
  <img src="assets/icon.png" alt="Mathaka icon" width="128" height="128" />
</p>

<h1 align="center">Mathaka</h1>

*Mathaka* (මතක) is the Sinhala word for memory. It is a single compiled program, written in Rust, that gathers the transcripts left behind by your coding agents—**T3 Code**, **Codex CLI**, **Antigravity**, and **Claude Code**—and keeps them in one local SQLite database where they can be searched in a fraction of a millisecond.

It does not require Python. It does not require Docker, a vector database, an account, an internet connection, or another language model to summarise what the first language model said. Most "memory" tools are elaborate machines for forgetting slowly and expensively; this one merely keeps a clean ledger on your own disk.

---

## Why it exists

A programmer who works across two or three coding agents soon discovers that his past work is scattered across half a dozen hidden directories in incompatible formats—nested JSON lines full of base64 screenshots, private SQLite projections, and markdown notes buried inside UUID folders. When he wants to know why a migration was written a certain way last Tuesday, he either re-explains the whole history or gives up.

Mathaka reads those records where they already sit, discards the noise, scrubs out leaked keys, and writes the plain text into `~/.mathaka/memory.db` with an FTS5 full-text index. It never alters the original files. The past stays as it was written.

---

## Installation

### Homebrew (macOS and Linux)

```bash
brew install fivetwentythree/tap/mathaka
mathaka setup
```

### One-line installer (macOS and Linux, no Rust required)

```bash
curl -fsSL https://raw.githubusercontent.com/fivetwentythree/mathaka/main/install.sh | sh
```

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/fivetwentythree/mathaka/main/install.ps1 | iex
```

### Cargo (any platform)

```bash
cargo install --git https://github.com/fivetwentythree/mathaka
mathaka setup
```

---

## First-time setup

One command does the work:

```bash
mathaka setup
```

It inspects your machine and performs four plain steps:

1. **Indexes your existing sessions** into `~/.mathaka/memory.db`.
2. **Connects the MCP server** to whichever harnesses are installed—**Codex CLI** (`~/.codex/config.toml`), **Antigravity** (`~/.gemini/antigravity/mcp_config.json`, following symlinks intact), and **Claude Code** (`~/.claude.json`). For **T3 Code**, which manages its own server list, it prints the single entry to add under *Settings → MCP Servers*.
3. **Writes reference templates** into `~/.mathaka/integrations/` for inspection or manual use.
4. **Installs a 60-second background sync** (`launchd` on macOS, `systemd --user` on Linux, or a Task Scheduler script on Windows).

If you prefer to see what a program intends to touch before letting it touch anything:

```bash
mathaka setup --dry-run          # show every change without writing a byte
mathaka setup --agents-md        # also add the two-step lookup rule to ~/AGENTS.md
mathaka setup --no-daemon        # skip the 60-second background job
mathaka setup --no-mcp           # do not edit harness configuration files
```

Everything `setup` puts in place can be taken back cleanly:

```bash
mathaka uninstall --dry-run      # preview removal
mathaka uninstall                # remove MCP entries and background sync, keep the database
mathaka uninstall --purge-db     # remove ~/.mathaka/ as well
```

---

## Everyday use

You do not even need to run `setup` to try it. If you search before the database exists, Mathaka indexes your logs on the spot and answers immediately.

```bash
mathaka search "sqlite wal" --limit 10
mathaka search "migration" --repo my-app --harness codex
mathaka sql "SELECT seq, role, substr(content, 1, 140) FROM events WHERE session_id = '...' AND seq BETWEEN 5 AND 15 ORDER BY seq"
mathaka doctor
mathaka stats
mathaka bench
```

---

## What it reads

Mathaka opens every source strictly read-only. It never writes to your harness directories and stops before any unfinished line written by a live agent.

| Harness | Default location | Override |
|---|---|---|
| **T3 Code** | `~/.t3/userdata/statev2.sqlite` | `T3_STATE_DB` |
| **Codex CLI** | `~/.codex/sessions/**/*.jsonl`, `~/.codex/archived_sessions/**/*.jsonl` | `CODEX_HOME` |
| **Antigravity** | `~/.gemini/antigravity*/brain/`, `~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain/` | `ANTIGRAVITY_BRAIN_DIRS` |
| **Claude Code** | `~/.claude/projects/**/*.jsonl` | `CLAUDE_PROJECTS_DIR` |

To override defaults without environment variables, place a small JSON file at `~/.mathaka/config.json` (or point `MATHAKA_CONFIG` at another path):

```json
{
  "db_path": "~/.mathaka/memory.db",
  "codex_dirs": [],
  "antigravity_brain_dirs": [],
  "claude_projects_dirs": [],
  "disabled_harnesses": []
}
```

If that file is malformed, Mathaka refuses to guess and tells you where the error is.

---

## Measured speed

Figures taken directly from `mathaka bench` on real local logs (229 MB of queried data across 232 session files on Apple Silicon; your disk will differ, though not by an order of magnitude):

| Measurement | Result |
|---|---|
| Cold full ingest | **163 MB/s** (~7,250 events/s) |
| Incremental no-op sync | **4.7 ms** median |
| FTS5 search (20 queries) | **0.22 ms** P50 · **0.71 ms** P95 |
| Binary startup | **2.1 ms** |
| Database footprint | **~10× smaller** than the raw logs read |

---

## MCP interface

`mathaka mcp` speaks plain newline-delimited JSON-RPC 2.0 over standard input and output. No web server runs in the background. It exposes two tools, both strictly read-only:

1. `search_memory(query, repo?, harness?, limit?)` — BM25-ranked FTS5 search returning short snippets with `(session_id, seq, repo, ts, harness)`.
2. `sql_memory(sql)` — a raw `SELECT` escape hatch for joins, date ranges, or reading the turns immediately before and after a match.

---

## Restraints and safeguards

A tool that reads private work ought to be suspicious of itself:

- **Read-only by construction.** Queries open the database with `SQLITE_OPEN_READ_ONLY`, enable `PRAGMA query_only = ON`, and install a SQLite authorizer callback that rejects `INSERT`, `UPDATE`, `DELETE`, `DROP`, `ALTER`, `ATTACH`, `DETACH`, and `PRAGMA` writes.
- **Bounded work and output.** A progress handler interrupts any runaway query after **250 ms**, and every response—headers and echoed query included—is capped at **50 rows** and **12 KiB**.
- **Secrets scrubbed before storage.** OpenAI, Anthropic, GitHub, AWS, Google, Slack, Bearer, JWT, PEM private key blocks, and structured JSON/env/YAML credentials are redacted before text is clipped or indexed. Newly created database directories and files are restricted to owner-only permissions (`0700` / `0600`) without altering existing shared directories.
- **Honest accounting.** Watermarks commit in the same SQLite transaction as the events they cover. Rewrites—even equal-length rewrites within the same second—are detected via nanosecond timestamps and prefix hashes. When T3 Code wraps Codex or Antigravity, repo-scoped BLAKE3 deduplication keeps one copy of the turn without silencing distinct projects.

---

## License

MIT. See [LICENSE](LICENSE).
