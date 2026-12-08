<p align="center">
  <img src="assets/icon.png" alt="Mathaka icon" width="128" height="128" />
</p>

<h1 align="center">Mathaka</h1>

You remember why you put off a database migration. You remember discussing it on Tuesday. What you have forgotten is which coding agent you were using.

Mathaka lets you search those conversations from your terminal. Give it a few words you remember. It looks through the records left by T3 Code, Codex CLI, Antigravity, and Claude Code, and shows you the passages where those words occur.

*මතක* (*mathaka*) means *memory* in Sinhala. The program is a single Rust binary. It keeps its index in a SQLite file on your computer and can search it offline.

## Install and try it

On macOS or Linux with Homebrew, two commands are enough to find your first conversation.

```sh
brew install fivetwentythree/tap/mathaka
mathaka search migration
```

The first search builds the index. Later searches use it. Run `mathaka sync` to pick up new conversations, or `mathaka setup` to keep the index up to date in the background.

<details>
<summary>Other ways to install</summary>

**macOS or Linux** — the shell installer downloads a release and runs setup.

```sh
curl -fsSL https://raw.githubusercontent.com/fivetwentythree/mathaka/main/install.sh | sh
```

**Windows** — run the installer in PowerShell. It also runs setup.

```powershell
irm https://raw.githubusercontent.com/fivetwentythree/mathaka/main/install.ps1 | iex
```

**From source** — if you have Rust and a C compiler, Cargo can build and install the current source.

```sh
cargo install --git https://github.com/fivetwentythree/mathaka
```

</details>

## Find a conversation

Suppose you drew up a list of cleaning tasks last week. Start with the two words you remember.

```sh
mathaka search cleaning tasks
```

If several projects turn up, run `mathaka stats` to see their names. Use `--repo` to pick one, or `--harness` if you remember which agent you used.

```sh
mathaka search cleaning tasks --repo my-app
mathaka search '"release checklist"' --harness codex --limit 5
```

The second command looks for the words *release checklist* together, in that order. In a shell such as Bash or Zsh, the outer single quotes pass the inner double quotes to the search engine. Use `--json` if another program will read the results.

You can ask a short question directly.

```sh
mathaka search "where did we plan cleaning tasks?"
```

Mathaka recognises common question openings and searches the remaining words. Use words from the conversation you want to find. Matching uses keywords and word stems.

Each result gives you a command such as `mathaka show 42`. Copy the command beside the passage you recognise. It opens the message with the turns around it, so you can read what led to the decision and what happened next. Run `mathaka search --help` for more examples.

## Set up your agents

Run `mathaka setup --dry-run` to see the proposed changes. Run `mathaka setup` to apply them.

Setup indexes your sessions, configures the installed agents that it recognises, and writes copies of the integration files to `~/.mathaka/integrations/`. It connects Codex CLI, Antigravity, and Claude Code through MCP. For T3 Code, it prints an entry you can paste into **Settings → MCP Servers**.

On macOS and Linux, setup schedules a sync every minute with `launchd` or a user `systemd` timer. On Windows it prints the PowerShell command to register the scheduled task.

| If you want to… | Run |
|---|---|
| Sync by hand | `mathaka setup --no-daemon` |
| Keep control of your agent configuration | `mathaka setup --no-mcp` |
| Add lookup instructions to `~/AGENTS.md` | `mathaka setup --agents-md` |
| Check which sources Mathaka found and whether the index is healthy | `mathaka doctor` |

## What Mathaka reads and keeps

Mathaka opens the source logs for reading. If an agent is halfway through writing a line, Mathaka leaves that line for the next sync. It saves the searchable text in `~/.mathaka/memory.db`, trims bulky tool output, and redacts recognised secrets such as API keys, bearer tokens, and private key blocks before indexing. The database still contains your conversations. New database files on Unix are readable and writable only by their owner.

| Source | Usual location | Environment setting |
|---|---|---|
| T3 Code | `~/.t3/userdata/statev2.sqlite` | `T3_STATE_DB` |
| Codex CLI | `~/.codex/sessions/` and `~/.codex/archived_sessions/` | `CODEX_HOME` |
| Antigravity | `~/.gemini/antigravity*/brain/` and `~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain/` | `ANTIGRAVITY_BRAIN_DIRS` |
| Claude Code | `~/.claude/projects/` | `CLAUDE_PROJECTS_DIR` |
| Gemini web, with the optional browser extension | `~/.mathaka/browser/` | `MATHAKA_BROWSER_DIR` |

To include Gemini web conversations, follow the [browser extension setup guide](extensions/brave-gemini/README.md).

You can also put settings in `~/.mathaka/config.json`, or set `MATHAKA_CONFIG` to the path of another file. For example, this adds a directory of old Codex logs and skips Claude Code.

```json
{
  "codex_dirs": ["~/archives/codex"],
  "disabled_harnesses": ["claude"]
}
```

Other settings include `db_path`, `antigravity_brain_dirs`, and `claude_projects_dirs`.

## How an agent searches

`mathaka mcp` accepts newline-delimited JSON-RPC over standard input and output. It gives an agent two read-only tools.

1. `search_memory(query, repo?, harness?, limit?)` finds matching passages and ranks them with SQLite FTS5. Each match includes its session ID and sequence number.
2. `sql_memory(sql)` accepts a read-only SQL query. The agent can take the session ID and sequence number from a match and read the messages on either side of it.

Queries use a read-only SQLite connection. A SQLite authorizer checks what each query may do. The default time limit is 250 ms, and each result is capped at 50 rows and 12 KiB.

## Speed

One Apple Silicon machine indexed 229 MB across 232 session files. These are the figures from that run. Use `mathaka bench` to measure your own logs.

| Measurement | Result |
|---|---|
| First full index | 163 MB/s, about 7,250 events/s |
| Sync when nothing had changed | 4.7 ms median |
| Full-text search, 20 queries | 0.22 ms median, 0.71 ms at the 95th percentile |
| Program startup | 2.1 ms |
| Database size | About one tenth of the source logs |

## Remove Mathaka

Run `mathaka uninstall --dry-run` to preview removal. Run `mathaka uninstall` to remove the integrations and keep your index. Add `--purge-db` only if you also want to delete the database and the contents of `~/.mathaka/`. If you installed the binary with Homebrew, remove it afterward with `brew uninstall mathaka`.

## License

[MIT](LICENSE).
