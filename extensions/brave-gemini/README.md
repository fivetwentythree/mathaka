# Mathaka — Brave / Chromium Extension for Gemini Web

Captures your `https://gemini.google.com` chats locally into Mathaka (`~/.mathaka/memory.db`) via Chrome/Brave Native Messaging—no open localhost ports, no cloud relay, and secrets are automatically redacted on ingest.

## Setup (2 steps)

1. **Install the Native Messaging host manifest:**
   ```bash
   mathaka browser install-host --browser brave
   ```
   *(Pass `--browser chrome` or `--browser all` if you also use Chrome/Chromium/Arc.)*

2. **Load the unpacked extension in Brave:**
   - Open `brave://extensions`
   - Toggle **Developer mode** (top right)
   - Click **Load unpacked** and select this `extensions/brave-gemini` directory
   - Reload any open `gemini.google.com` tab

Click the Mathaka toolbar icon to verify **Connected**, pause capture, or manually trigger a sync.

## Searching captured Gemini chats

```bash
mathaka search "your query" --harness gemini_web
```

Or via MCP in T3 Code, Codex CLI, Antigravity, or Claude Code:
> "Search `mathaka` (`harness: gemini_web`) for what I discussed on Gemini about ..."
