use crate::store::{search_memory, sql_memory, ReadOnlyDb, DEFAULT_TIMEOUT_MS};
use crate::util::{default_data_dir, home_dir};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::Command;

const SUPPORTED_MCP_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];
const AGENTS_START: &str = "<!-- mathaka:start -->";
const AGENTS_END: &str = "<!-- mathaka:end -->";

pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|r| SUPPORTED_MCP_VERSIONS.iter().copied().find(|&v| v == r))
        .unwrap_or(SUPPORTED_MCP_VERSIONS[0])
}

pub fn run_mcp_stdio(db_path: &Path) -> Result<(), String> {
    let (stdin, stdout) = (io::stdin(), io::stdout());
    let (mut reader, mut writer) = (io::BufReader::new(stdin.lock()), io::BufWriter::new(stdout.lock()));
    let mut ro_db = ReadOnlyDb::open(db_path, DEFAULT_TIMEOUT_MS).ok();
    let mut line = String::with_capacity(4096);

    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_line(&mut writer, &json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":format!("parse error: {e}")}}))?;
                continue;
            }
        };
        let id = req.get("id").cloned();
        if req.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
            write_line(&mut writer, &json!({"jsonrpc":"2.0","id":id.unwrap_or(Value::Null),"error":{"code":-32600,"message":"Invalid Request: jsonrpc must be \"2.0\""}}))?;
            continue;
        }
        let Some(req_id) = id else { continue };
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let resp = match method {
            "initialize" => json!({
                "jsonrpc": "2.0", "id": req_id,
                "result": {
                    "protocolVersion": negotiate_protocol_version(params.get("protocolVersion").and_then(|v| v.as_str())),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "mathaka", "version": env!("CARGO_PKG_VERSION")}
                }
            }),
            "ping" => json!({"jsonrpc": "2.0", "id": req_id, "result": {}}),
            "tools/list" => json!({"jsonrpc": "2.0", "id": req_id, "result": {"tools": tool_defs()}}),
            "tools/call" => handle_tool_call(&req_id, &params, db_path, &mut ro_db),
            _ => json!({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": format!("Method not found: {method}")}}),
        };
        write_line(&mut writer, &resp)?;
    }
    Ok(())
}

fn handle_tool_call(req_id: &Value, params: &Value, db_path: &Path, ro_db: &mut Option<ReadOnlyDb>) -> Value {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    if ro_db.is_none() {
        match ReadOnlyDb::open(db_path, DEFAULT_TIMEOUT_MS) {
            Ok(db) => *ro_db = Some(db),
            Err(e) => return tool_resp(req_id, &format!("memory DB unavailable at {}: {e}", db_path.display()), true),
        }
    }
    let db = ro_db.as_ref().unwrap();
    match name {
        "search_memory" => {
            let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let r = args.get("repo").and_then(|v| v.as_str());
            let h = args.get("harness").and_then(|v| v.as_str());
            let l = args.get("limit").and_then(|v| v.as_u64()).map(|n| n as usize);
            match search_memory(db, q, r, h, l) {
                Ok(res) => tool_resp(req_id, &serde_json::to_string(&res).unwrap_or_default(), false),
                Err(e) => tool_resp(req_id, &e, true),
            }
        }
        "sql_memory" => match sql_memory(db, args.get("sql").and_then(|v| v.as_str()).unwrap_or("")) {
            Ok(res) => tool_resp(req_id, &serde_json::to_string(&res).unwrap_or_default(), false),
            Err(e) => tool_resp(req_id, &e, true),
        },
        _ => json!({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32602, "message": format!("Unknown tool: {name}")}}),
    }
}

fn tool_resp(req_id: &Value, text: &str, is_err: bool) -> Value {
    json!({"jsonrpc":"2.0","id":req_id,"result":{"content":[{"type":"text","text":text}],"isError":is_err}})
}

fn write_line<W: Write>(w: &mut W, v: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *w, v).map_err(|e| e.to_string())?;
    w.write_all(b"\n").map_err(|e| e.to_string())?;
    w.flush().map_err(|e| e.to_string())
}

fn tool_defs() -> Value {
    json!([
        {
            "name": "search_memory",
            "description": "Fast read-only SQLite FTS5 bm25() search across T3 Code, Codex CLI, Antigravity, Claude Code, and Gemini Web session history (capped at 50 rows / 12 KB).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search with topic words or a short question such as 'where did we plan cleaning tasks?'. Enclose an exact phrase in double quotes."},
                    "repo": {"type": "string"},
                    "harness": {"type": "string", "enum": ["t3", "codex", "antigravity", "claude", "gemini_web"]},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 20}
                },
                "required": ["query"]
            }
        },
        {
            "name": "sql_memory",
            "description": "Strictly read-only SQLite SQL escape hatch (authorizer-sandboxed, 250 ms timeout, max 50 rows / 12 KB).",
            "inputSchema": {
                "type": "object",
                "properties": {"sql": {"type": "string"}},
                "required": ["sql"]
            }
        }
    ])
}

pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

fn mcp_args_for(db_override: Option<&Path>, cmd: &str) -> Vec<String> {
    match db_override {
        Some(p) => vec!["--db".into(), p.to_string_lossy().into_owned(), cmd.into()],
        None => vec![cmd.into()],
    }
}

pub fn agents_snippet(db_override: Option<&Path>) -> String {
    let db_disp = db_override
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "~/.mathaka/memory.db".into());
    format!(
        "## Local Session Memory (Mathaka MCP)\n\nRead-only SQLite FTS5 memory at `{db_disp}` (T3 Code, Codex CLI, Antigravity, Claude Code).\n\
         - Schema: `sessions(session_id,harness,repo,project_path,started_at,updated_at,source_path)`, `events(id,session_id,seq,harness,repo,ts,role,kind,content,content_hash)`, `events_fts(content)`.\n\
         - 2-step lookup: 1) `search_memory(query, repo?, harness?, limit?)`; 2) `sql_memory` with `SELECT seq,role,kind,content FROM events WHERE session_id='...' AND seq BETWEEN <seq-5> AND <seq+5> ORDER BY seq`.\n"
    )
}

pub fn write_integration_files(out_dir: &Path, bin: &str, db_override: Option<&Path>) -> Result<Vec<String>, String> {
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let data_dir = default_data_dir().to_string_lossy().into_owned();
    let db_str = db_override.map(|p| p.to_string_lossy().into_owned());
    let args_json = serde_json::to_string(&mcp_args_for(db_override, "mcp")).unwrap_or_else(|_| "[\"mcp\"]".into());
    let bin_json = serde_json::to_string(bin).unwrap_or_else(|_| format!("\"{bin}\""));
    let cli_db = db_str.as_deref().map(|d| format!("--db \"{d}\" ")).unwrap_or_default();
    let db_disp = db_str.as_deref().unwrap_or("~/.mathaka/memory.db");

    let plist_args: String = std::iter::once(bin.to_string())
        .chain(mcp_args_for(db_override, "sync"))
        .map(|a| format!("    <string>{}</string>\n", xml_escape(&a)))
        .collect();

    let files = [
        ("mcp-configs.md", format!(
            "# Mathaka (`mathaka`) MCP Configs\n\nBinary: `{bin}` | DB: `{db_disp}`\n\n\
             ## Codex CLI (`~/.codex/config.toml`)\n```toml\n[mcp_servers.mathaka]\ncommand = {bin_json}\nargs = {args_json}\n```\n\n\
             ## Antigravity (`~/.gemini/antigravity/mcp_config.json`)\n```json\n{{\"mcpServers\":{{\"mathaka\":{{\"command\":{bin_json},\"args\":{args_json}}}}}}}\n```\n\n\
             ## T3 Code\n```json\n{{\"name\":\"mathaka\",\"transport\":\"stdio\",\"command\":{bin_json},\"args\":{args_json}}}\n```\n\n\
             ## Claude Code\n```bash\nclaude mcp add --scope user mathaka -- \"{bin}\" {cli_db}mcp\n```\n"
        )),
        ("AGENTS.md.snippet", agents_snippet(db_override)),
        ("com.mathaka.sync.plist", format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>com.mathaka.sync</string>\n  <key>ProgramArguments</key>\n  <array>\n{plist_args}  </array>\n  \
             <key>StartInterval</key><integer>60</integer>\n  <key>RunAtLoad</key><true/>\n  <key>StandardOutPath</key><string>{}/sync.log</string>\n  \
             <key>StandardErrorPath</key><string>{}/sync.err</string>\n  <key>ProcessType</key><string>Background</string>\n</dict>\n</plist>\n",
            xml_escape(&data_dir), xml_escape(&data_dir)
        )),
        ("mathaka-sync.service", format!("[Unit]\nDescription=Mathaka memory sync\n\n[Service]\nType=oneshot\nExecStart=\"{bin}\" {cli_db}sync\n")),
        ("mathaka-sync.timer", "[Unit]\nDescription=Mathaka 60s sync timer\n\n[Timer]\nOnBootSec=30s\nOnUnitActiveSec=60s\n\n[Install]\nWantedBy=timers.target\n".into()),
        ("install-sync-windows.ps1", format!(
            "$Action = New-ScheduledTaskAction -Execute \"{bin}\" -Argument \"{cli_db}sync\"\n\
             $Trigger = New-ScheduledTaskTrigger -Once -At (Get-Date) -RepetitionInterval (New-TimeSpan -Minutes 1)\n\
             Register-ScheduledTask -TaskName \"mathaka-sync\" -Action $Action -Trigger $Trigger -Force\n"
        )),
    ];

    let mut written = Vec::with_capacity(files.len());
    for (name, body) in files {
        let p = out_dir.join(name);
        fs::write(&p, body).map_err(|e| e.to_string())?;
        written.push(p.to_string_lossy().into_owned());
    }
    Ok(written)
}

#[derive(Debug, Clone)]
pub struct WireAction {
    pub harness: String,
    pub path: String,
    pub detail: String,
}

/// Safely and idempotently wire Mathaka MCP into every detected local harness config,
/// preserving symlinks, permissions, and all other entries.
pub fn auto_wire_mcp(bin: &str, db_override: Option<&Path>, dry_run: bool) -> Result<Vec<WireAction>, String> {
    let home = home_dir();
    let args = mcp_args_for(db_override, "mcp");
    let mut actions = Vec::new();

    // 1. Codex CLI (~/.codex/config.toml)
    let codex_dir = home.join(".codex");
    if codex_dir.is_dir() {
        let cfg = codex_dir.join("config.toml");
        let bin_j = serde_json::to_string(bin).map_err(|e| e.to_string())?;
        let args_j = serde_json::to_string(&args).map_err(|e| e.to_string())?;
        let section = format!("[mcp_servers.mathaka]\ncommand = {bin_j}\nargs = {args_j}\n");
        let cur = read_optional(&cfg)?;
        let next = upsert_toml_section(&cur, "mcp_servers.mathaka", &section);
        let status = apply_text(&cfg, &cur, &next, dry_run)?;
        actions.push(WireAction { harness: "Codex CLI".into(), path: cfg.display().to_string(), detail: status });
    }

    // 2. Antigravity (~/.gemini/antigravity/mcp_config.json — preserves symlinks!)
    let ag_dir = home.join(".gemini/antigravity");
    if ag_dir.is_dir() {
        let cfg = ag_dir.join("mcp_config.json");
        let entry = json!({"command": bin, "args": args});
        let status = upsert_json_mcp(&cfg, entry, dry_run)?;
        actions.push(WireAction { harness: "Antigravity".into(), path: cfg.display().to_string(), detail: status });
    }

    // 3. Claude Code (~/.claude.json)
    let claude_cfg = home.join(".claude.json");
    if claude_cfg.is_file() || home.join(".claude").is_dir() {
        let entry = json!({"type": "stdio", "command": bin, "args": args});
        let status = upsert_json_mcp(&claude_cfg, entry, dry_run)?;
        actions.push(WireAction { harness: "Claude Code".into(), path: claude_cfg.display().to_string(), detail: status });
    }

    // 4. T3 Code (managed via T3 Code UI / t3_mcp_server_update, never a static JSON file)
    if home.join(".t3/userdata/statev2.sqlite").is_file() {
        actions.push(WireAction {
            harness: "T3 Code".into(),
            path: "Settings -> MCP Servers".into(),
            detail: format!("add stdio server `mathaka` -> `{bin}` with args {:?}", args),
        });
    }

    Ok(actions)
}

/// Remove only Mathaka's MCP entries from Codex CLI, Antigravity, and Claude Code configs.
pub fn unwire_mcp(dry_run: bool) -> Result<Vec<WireAction>, String> {
    let home = home_dir();
    let mut actions = Vec::new();

    let codex_cfg = home.join(".codex/config.toml");
    if codex_cfg.is_file() {
        let cur = read_optional(&codex_cfg)?;
        let next = remove_toml_section(&cur, "mcp_servers.mathaka");
        if next != cur {
            let detail = if dry_run { "would remove [mcp_servers.mathaka]".into() } else {
                write_preserving_target(&codex_cfg, &next)?;
                "removed [mcp_servers.mathaka]".into()
            };
            actions.push(WireAction { harness: "Codex CLI".into(), path: codex_cfg.display().to_string(), detail });
        }
    }

    for (harness, rel) in [("Antigravity", ".gemini/antigravity/mcp_config.json"), ("Claude Code", ".claude.json")] {
        let cfg = home.join(rel);
        if cfg.is_file() {
            if let Some(detail) = remove_json_mcp(&cfg, dry_run)? {
                actions.push(WireAction { harness: harness.into(), path: cfg.display().to_string(), detail });
            }
        }
    }
    Ok(actions)
}

/// Idempotently insert or update the Mathaka block inside an `AGENTS.md` file using HTML markers.
pub fn upsert_agents_md(path: &Path, db_override: Option<&Path>, dry_run: bool) -> Result<WireAction, String> {
    let cur = read_optional(path)?;
    let block = format!("{AGENTS_START}\n{}{AGENTS_END}\n", agents_snippet(db_override));
    let next = replace_marked_block(&cur, &block);
    let detail = apply_text(path, &cur, &next, dry_run)?;
    Ok(WireAction { harness: "AGENTS.md".into(), path: path.display().to_string(), detail })
}

pub fn remove_agents_md(path: &Path, dry_run: bool) -> Result<Option<WireAction>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    let cur = read_optional(path)?;
    let next = remove_marked_block(&cur);
    if next == cur {
        return Ok(None);
    }
    let detail = if dry_run { "would remove Mathaka block".into() } else {
        write_preserving_target(path, &next)?;
        "removed Mathaka block".into()
    };
    Ok(Some(WireAction { harness: "AGENTS.md".into(), path: path.display().to_string(), detail }))
}

fn upsert_json_mcp(path: &Path, entry: Value, dry_run: bool) -> Result<String, String> {
    let cur = read_optional(path)?;
    let mut root: Value = if cur.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&cur).map_err(|e| format!("refusing to modify malformed JSON {}: {e}", path.display()))?
    };
    let obj = root
        .as_object_mut()
        .ok_or_else(|| format!("expected JSON object in {}", path.display()))?;
    let servers = obj
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| format!("expected `mcpServers` object in {}", path.display()))?;
    if servers.get("mathaka") == Some(&entry) {
        return Ok("already configured".into());
    }
    servers.insert("mathaka".into(), entry);
    let mut next = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    next.push('\n');
    apply_text(path, &cur, &next, dry_run)
}

fn remove_json_mcp(path: &Path, dry_run: bool) -> Result<Option<String>, String> {
    let cur = read_optional(path)?;
    if cur.trim().is_empty() {
        return Ok(None);
    }
    let mut root: Value = serde_json::from_str(&cur)
        .map_err(|e| format!("refusing to modify malformed JSON {}: {e}", path.display()))?;
    let removed = root
        .get_mut("mcpServers")
        .and_then(|v| v.as_object_mut())
        .and_then(|m| m.remove("mathaka"))
        .is_some();
    if !removed {
        return Ok(None);
    }
    if dry_run {
        return Ok(Some("would remove mcpServers.mathaka".into()));
    }
    let mut next = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    next.push('\n');
    write_preserving_target(path, &next)?;
    Ok(Some("removed mcpServers.mathaka".into()))
}

pub fn upsert_toml_section(src: &str, table: &str, block: &str) -> String {
    let stripped = remove_toml_section(src, table);
    let trimmed = stripped.trim_end_matches('\n');
    if trimmed.is_empty() {
        block.to_string()
    } else {
        format!("{trimmed}\n\n{block}")
    }
}

pub fn remove_toml_section(src: &str, table: &str) -> String {
    let header = format!("[{table}]");
    let mut out = Vec::new();
    let mut skipping = false;
    for line in src.lines() {
        let t = line.trim();
        if t.starts_with('[') && !t.starts_with("[[") {
            skipping = t == header;
        }
        if !skipping {
            out.push(line);
        }
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    if out.is_empty() { String::new() } else { format!("{}\n", out.join("\n")) }
}

fn replace_marked_block(src: &str, block: &str) -> String {
    let cleaned = remove_marked_block(src);
    let trimmed = cleaned.trim_end_matches('\n');
    if trimmed.is_empty() {
        block.to_string()
    } else {
        format!("{trimmed}\n\n{block}")
    }
}

fn remove_marked_block(src: &str) -> String {
    let Some(s) = src.find(AGENTS_START) else { return src.to_string() };
    let Some(e_rel) = src[s..].find(AGENTS_END) else { return src.to_string() };
    let end = s + e_rel + AGENTS_END.len();
    let before = src[..s].trim_end_matches('\n');
    let after = src[end..].trim_start_matches('\n');
    match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!("{after}\n"),
        (false, true) => format!("{before}\n"),
        (false, false) => format!("{before}\n\n{after}"),
    }
}

fn apply_text(path: &Path, cur: &str, next: &str, dry_run: bool) -> Result<String, String> {
    if cur == next {
        return Ok("already configured".into());
    }
    if dry_run {
        return Ok(if cur.is_empty() { "would create".into() } else { "would update".into() });
    }
    write_preserving_target(path, next)?;
    Ok(if cur.is_empty() { "created".into() } else { "updated".into() })
}

fn read_optional(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("failed to read {}: {e}", path.display())),
    }
}

/// Write atomically to the canonical symlink target (never replacing a symlink with a regular file)
/// while preserving existing file permissions.
fn write_preserving_target(path: &Path, content: &str) -> Result<(), String> {
    let target: PathBuf = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let prev_perms = fs::metadata(&target).ok().map(|m| m.permissions());
    let tmp = target.with_extension(format!("mathaka-tmp-{}", std::process::id()));
    fs::write(&tmp, content).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    if let Some(perms) = prev_perms {
        let _ = fs::set_permissions(&tmp, perms);
    }
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("failed to replace {}: {e}", target.display())
    })
}

pub fn install_background_sync(out_dir: &Path, dry_run: bool) -> Result<String, String> {
    let home = home_dir();
    #[cfg(target_os = "macos")]
    {
        let dir = home.join("Library/LaunchAgents");
        let dst = dir.join("com.mathaka.sync.plist");
        if dry_run {
            return Ok(format!("would install LaunchAgent at {}", dst.display()));
        }
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        fs::copy(out_dir.join("com.mathaka.sync.plist"), &dst).map_err(|e| e.to_string())?;
        let dst_s = dst.to_string_lossy().into_owned();
        if std::env::var_os("MATHAKA_SKIP_DAEMON_ACTIVATION").is_some()
            || dst_s.starts_with("/tmp/")
            || dst_s.starts_with("/var/folders/")
            || dst_s.starts_with("/private/var/folders/")
        {
            return Ok(format!("wrote LaunchAgent at {} (activation skipped)", dst.display()));
        }
        let _ = Command::new("launchctl").args(["unload", &dst_s]).output();
        let st = Command::new("launchctl").args(["load", "-w", &dst_s]).status().map_err(|e| e.to_string())?;
        if !st.success() {
            return Err(format!("launchctl load failed: {st}"));
        }
        Ok(format!("loaded macOS LaunchAgent at {}", dst.display()))
    }
    #[cfg(target_os = "linux")]
    {
        let dir = home.join(".config/systemd/user");
        if dry_run {
            return Ok(format!("would install systemd --user timer in {}", dir.display()));
        }
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        for f in ["mathaka-sync.service", "mathaka-sync.timer"] {
            fs::copy(out_dir.join(f), dir.join(f)).map_err(|e| e.to_string())?;
        }
        if std::env::var_os("MATHAKA_SKIP_DAEMON_ACTIVATION").is_some() {
            return Ok(format!("wrote systemd units in {} (activation skipped)", dir.display()));
        }
        let _ = Command::new("systemctl").args(["--user", "daemon-reload"]).status();
        let st = Command::new("systemctl").args(["--user", "enable", "--now", "mathaka-sync.timer"]).status().map_err(|e| e.to_string())?;
        if !st.success() {
            return Err(format!("systemctl enable failed: {st}"));
        }
        Ok(format!("enabled systemd --user timer in {}", dir.display()))
    }
    #[cfg(target_os = "windows")]
    {
        let _ = (home, dry_run);
        Ok(format!("run: powershell -ExecutionPolicy Bypass -File \"{}\"", out_dir.join("install-sync-windows.ps1").display()))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (home, out_dir, dry_run);
        Ok("templates generated; schedule `mathaka sync` via cron every minute".into())
    }
}

pub fn uninstall_background_sync(dry_run: bool) -> Result<Option<String>, String> {
    let home = home_dir();
    #[cfg(target_os = "macos")]
    {
        let dst = home.join("Library/LaunchAgents/com.mathaka.sync.plist");
        if !dst.exists() {
            return Ok(None);
        }
        if dry_run {
            return Ok(Some(format!("would unload and remove {}", dst.display())));
        }
        let dst_s = dst.to_string_lossy().into_owned();
        if !dst_s.starts_with("/tmp/") && !dst_s.starts_with("/var/folders/") && !dst_s.starts_with("/private/var/folders/") {
            let _ = Command::new("launchctl").args(["unload", &dst_s]).output();
        }
        fs::remove_file(&dst).map_err(|e| e.to_string())?;
        Ok(Some(format!("unloaded and removed {}", dst.display())))
    }
    #[cfg(target_os = "linux")]
    {
        let dir = home.join(".config/systemd/user");
        let timer = dir.join("mathaka-sync.timer");
        let svc = dir.join("mathaka-sync.service");
        if !timer.exists() && !svc.exists() {
            return Ok(None);
        }
        if dry_run {
            return Ok(Some(format!("would disable and remove systemd timer in {}", dir.display())));
        }
        let _ = Command::new("systemctl").args(["--user", "disable", "--now", "mathaka-sync.timer"]).output();
        let _ = fs::remove_file(&timer);
        let _ = fs::remove_file(&svc);
        let _ = Command::new("systemctl").args(["--user", "daemon-reload"]).output();
        Ok(Some(format!("disabled and removed systemd units in {}", dir.display())))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (home, dry_run);
        Ok(None)
    }
}
