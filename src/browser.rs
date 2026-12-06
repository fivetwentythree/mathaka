use crate::ingest::{sync_all, SourceConfig};
use crate::store::open_writable;
use crate::util::{home_dir, now_secs};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

pub const NATIVE_HOST_NAME: &str = "com.mathaka.browser";
pub const DEFAULT_EXTENSION_ID: &str = "eckkcgijkonnfkepaddpaaglnapdgdll";
const MAX_NATIVE_MSG_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SpoolLine {
    session_id: String,
    chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    role: String,
    content: String,
    ts: i64,
}

#[derive(Debug, Clone)]
struct CapturedTurn {
    role: String,
    content: String,
    ts: i64,
}

#[derive(Debug, Clone, Copy)]
struct WriteOutcome {
    changed: bool,
    rewritten: bool,
    written: usize,
    total: usize,
}

#[derive(Debug, Clone)]
pub struct HostAction {
    pub browser: String,
    pub path: String,
    pub detail: String,
}

pub fn read_native_message<R: Read>(r: &mut R) -> io::Result<Option<Value>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_NATIVE_MSG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("native message length out of bounds: {len}"),
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    let v = serde_json::from_slice::<Value>(&body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid JSON: {e}")))?;
    Ok(Some(v))
}

pub fn write_native_message<W: Write>(w: &mut W, v: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(v)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if bytes.len() > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native response exceeds Chrome 1 MiB limit",
        ));
    }
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()
}

pub fn run_native_host(db_path: &Path, spool_root: &Path) -> Result<(), String> {
    let (stdin, stdout) = (io::stdin(), io::stdout());
    let (mut reader, mut writer) = (stdin.lock(), stdout.lock());
    run_native_host_io(&mut reader, &mut writer, db_path, spool_root)
}

pub fn run_native_host_io<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    db_path: &Path,
    spool_root: &Path,
) -> Result<(), String> {
    while let Some(msg) = read_native_message(reader).map_err(|e| e.to_string())? {
        let resp = handle_native_message(&msg, db_path, spool_root);
        write_native_message(writer, &resp).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn handle_native_message(msg: &Value, db_path: &Path, spool_root: &Path) -> Value {
    match msg.get("type").and_then(|v| v.as_str()).unwrap_or("") {
        "ping" => json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "spool_dir": spool_root.display().to_string(),
            "db_path": db_path.display().to_string(),
        }),
        "sync_chat" => match handle_sync_chat(msg, db_path, spool_root) {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e }),
        },
        other => json!({ "ok": false, "error": format!("unknown message type: {other}") }),
    }
}

fn handle_sync_chat(msg: &Value, db_path: &Path, spool_root: &Path) -> Result<Value, String> {
    let raw_id = msg
        .get("chat_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing chat_id".to_string())?;
    let chat_id = sanitize_id(raw_id, 128)?;

    let raw_source = msg.get("source").and_then(|v| v.as_str()).unwrap_or("gemini");
    let source = sanitize_id(raw_source, 32)?.to_ascii_lowercase();

    let title = msg
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(240).collect::<String>());
    let url = msg
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .map(|s| s.chars().take(512).collect::<String>());

    let arr = msg
        .get("turns")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing turns array".to_string())?;
    let now = now_secs();
    let mut turns = Vec::with_capacity(arr.len());
    for item in arr {
        let role = match item.get("role").and_then(|v| v.as_str()).unwrap_or("") {
            "user" => "user",
            "assistant" | "model" => "assistant",
            _ => continue,
        };
        let content = item.get("content").and_then(|v| v.as_str()).unwrap_or("").trim();
        if content.is_empty() {
            continue;
        }
        let ts = item.get("ts").and_then(|v| v.as_i64()).filter(|&t| t > 0).unwrap_or(now);
        turns.push(CapturedTurn { role: role.to_string(), content: content.to_string(), ts });
    }
    if turns.is_empty() {
        return Ok(json!({
            "ok": true,
            "chat_id": chat_id,
            "written": 0,
            "total": 0,
            "rewritten": false,
            "synced_events": 0,
        }));
    }

    let source_dir = spool_root.join(&source);
    let file_path = source_dir.join(format!("{chat_id}.jsonl"));
    let session_id = format!("{source}:{chat_id}");
    let outcome = write_chat_jsonl(
        &file_path,
        &session_id,
        &chat_id,
        title.as_deref(),
        url.as_deref(),
        &turns,
    )?;

    let sync_now = msg.get("sync_now").and_then(|v| v.as_bool()).unwrap_or(true);
    let mut synced_events = 0usize;
    let mut sync_error: Option<String> = None;
    if outcome.changed && sync_now {
        match open_writable(db_path) {
            Ok(mut conn) => {
                let cfg = SourceConfig {
                    browser_dirs: vec![spool_root.to_path_buf()],
                    ..Default::default()
                };
                match sync_all(&mut conn, &cfg) {
                    Ok(s) => synced_events = s.events_inserted,
                    Err(e) => sync_error = Some(e),
                }
            }
            Err(e) => sync_error = Some(e.to_string()),
        }
    }

    Ok(json!({
        "ok": true,
        "chat_id": chat_id,
        "session_id": session_id,
        "written": outcome.written,
        "total": outcome.total,
        "rewritten": outcome.rewritten,
        "synced_events": synced_events,
        "sync_error": sync_error,
    }))
}

fn sanitize_id(raw: &str, max_len: usize) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_len {
        return Err(format!("invalid identifier length: {}", trimmed.len()));
    }
    if trimmed.contains("..")
        || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("invalid identifier `{trimmed}`"));
    }
    Ok(trimmed.to_string())
}

fn write_chat_jsonl(
    path: &Path,
    session_id: &str,
    chat_id: &str,
    title: Option<&str>,
    url: Option<&str>,
    turns: &[CapturedTurn],
) -> Result<WriteOutcome, String> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let existing = read_existing_lines(path);
    let existing_title = existing.first().and_then(|l| l.title.as_deref());
    let title_same = title.is_none() || existing_title == title;

    let prefix_matches = !existing.is_empty()
        && existing.len() <= turns.len()
        && title_same
        && existing
            .iter()
            .zip(turns.iter())
            .all(|(old, new)| old.role == new.role && old.content == new.content);

    if prefix_matches {
        if existing.len() == turns.len() {
            return Ok(WriteOutcome {
                changed: false,
                rewritten: false,
                written: 0,
                total: existing.len(),
            });
        }
        // Pure append: O(new turns), keeps Mathaka's incremental byte watermark valid.
        let mut f = OpenOptions::new()
            .append(true)
            .open(path)
            .map_err(|e| format!("open {} for append failed: {e}", path.display()))?;
        let added = &turns[existing.len()..];
        for t in added {
            let rec = SpoolLine {
                session_id: session_id.to_string(),
                chat_id: chat_id.to_string(),
                title: title.map(str::to_string),
                url: url.map(str::to_string),
                role: t.role.clone(),
                content: t.content.clone(),
                ts: t.ts,
            };
            serde_json::to_writer(&mut f, &rec).map_err(|e| e.to_string())?;
            f.write_all(b"\n").map_err(|e| e.to_string())?;
        }
        f.flush().map_err(|e| e.to_string())?;
        return Ok(WriteOutcome {
            changed: true,
            rewritten: false,
            written: added.len(),
            total: turns.len(),
        });
    }

    // First write or turn edit/regeneration/title update: preserve timestamps on unchanged turns
    // and replace atomically so Mathaka detects the rewrite and purges stale rows.
    let tmp = path.with_extension(format!("jsonl.tmp.{}", std::process::id()));
    let mut f = fs::File::create(&tmp)
        .map_err(|e| format!("create {} failed: {e}", tmp.display()))?;
    set_private_file(&tmp);

    for (idx, t) in turns.iter().enumerate() {
        let stable_ts = existing
            .get(idx)
            .filter(|old| old.role == t.role && old.content == t.content)
            .map(|old| old.ts)
            .unwrap_or(t.ts);
        let rec = SpoolLine {
            session_id: session_id.to_string(),
            chat_id: chat_id.to_string(),
            title: title.or(existing_title).map(str::to_string),
            url: url.map(str::to_string),
            role: t.role.clone(),
            content: t.content.clone(),
            ts: stable_ts,
        };
        serde_json::to_writer(&mut f, &rec).map_err(|e| e.to_string())?;
        f.write_all(b"\n").map_err(|e| e.to_string())?;
    }
    f.flush().map_err(|e| e.to_string())?;
    drop(f);
    fs::rename(&tmp, path).map_err(|e| format!("rename {} -> {} failed: {e}", tmp.display(), path.display()))?;

    Ok(WriteOutcome {
        changed: true,
        rewritten: !existing.is_empty(),
        written: turns.len(),
        total: turns.len(),
    })
}

fn read_existing_lines(path: &Path) -> Vec<SpoolLine> {
    let Ok(f) = fs::File::open(path) else { return Vec::new() };
    let mut out = Vec::new();
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(rec) = serde_json::from_str::<SpoolLine>(&line) {
            out.push(rec);
        }
    }
    out
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if dir.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dir).map_err(|e| format!("create dir {} failed: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn set_private_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub fn validate_extension_id(id: &str) -> Result<String, String> {
    let clean = id.trim().to_ascii_lowercase();
    if clean.len() != 32 || !clean.bytes().all(|b| (b'a'..=b'p').contains(&b)) {
        return Err(format!(
            "invalid Chrome/Brave extension ID `{id}` (expected 32 characters in a-p)"
        ));
    }
    Ok(clean)
}

#[derive(Debug, Clone)]
pub struct BrowserHostTarget {
    pub id: &'static str,
    pub label: &'static str,
    pub profile_dir: PathBuf,
    pub manifest_path: PathBuf,
}

pub fn browser_host_targets() -> Vec<BrowserHostTarget> {
    let home = home_dir();
    let filename = format!("{NATIVE_HOST_NAME}.json");
    #[cfg(target_os = "macos")]
    let raw: &[(&str, &str, &str)] = &[
        ("brave", "Brave", "Library/Application Support/BraveSoftware/Brave-Browser"),
        ("chrome", "Google Chrome", "Library/Application Support/Google/Chrome"),
        ("chromium", "Chromium", "Library/Application Support/Chromium"),
        ("arc", "Arc", "Library/Application Support/Arc/User Data"),
        ("edge", "Microsoft Edge", "Library/Application Support/Microsoft Edge"),
    ];
    #[cfg(target_os = "linux")]
    let raw: &[(&str, &str, &str)] = &[
        ("brave", "Brave", ".config/BraveSoftware/Brave-Browser"),
        ("chrome", "Google Chrome", ".config/google-chrome"),
        ("chromium", "Chromium", ".config/chromium"),
        ("edge", "Microsoft Edge", ".config/microsoft-edge"),
    ];
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let raw: &[(&str, &str, &str)] = &[("brave", "Brave", ".mathaka/native-messaging")];

    raw.iter()
        .map(|&(id, label, rel)| {
            let profile_dir = home.join(rel);
            let manifest_path = profile_dir.join("NativeMessagingHosts").join(&filename);
            BrowserHostTarget { id, label, profile_dir, manifest_path }
        })
        .collect()
}

pub fn install_native_host(
    bin: &str,
    browser_filter: Option<&str>,
    extension_ids: &[String],
    dry_run: bool,
) -> Result<Vec<HostAction>, String> {
    let ids: Vec<String> = if extension_ids.is_empty() {
        vec![DEFAULT_EXTENSION_ID.to_string()]
    } else {
        extension_ids.iter().map(|s| validate_extension_id(s)).collect::<Result<_, _>>()?
    };
    let origins: Vec<String> = ids.iter().map(|id| format!("chrome-extension://{id}/")).collect();
    let manifest = json!({
        "name": NATIVE_HOST_NAME,
        "description": "Mathaka local memory bridge for browser AI chats",
        "path": bin,
        "type": "stdio",
        "allowed_origins": origins,
    });
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?
    );

    let targets = browser_host_targets();
    let selected: Vec<&BrowserHostTarget> = match browser_filter {
        Some("all") => targets.iter().filter(|t| t.profile_dir.is_dir()).collect(),
        Some(name) => {
            let hit: Vec<_> = targets
                .iter()
                .filter(|t| {
                    t.id.eq_ignore_ascii_case(name)
                        || (cfg!(target_os = "macos")
                            && name.eq_ignore_ascii_case("brave")
                            && t.id == "chrome")
                })
                .collect();
            if hit.is_empty() {
                return Err(format!(
                    "unknown browser `{name}` (expected brave, chrome, chromium, arc, edge, or all)"
                ));
            }
            hit
        }
        None => {
            let detected: Vec<_> = targets.iter().filter(|t| t.profile_dir.is_dir()).collect();
            if detected.is_empty() {
                targets.iter().filter(|t| t.id == "brave").collect()
            } else {
                detected
            }
        }
    };

    let mut actions = Vec::new();
    for t in selected {
        let p = &t.manifest_path;
        let path_s = p.display().to_string();
        let existed = p.is_file();
        if dry_run {
            actions.push(HostAction {
                browser: t.label.into(),
                path: path_s,
                detail: if existed { "would update" } else { "would install" }.into(),
            });
            continue;
        }
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create dir {} failed: {e}", parent.display()))?;
        }
        fs::write(p, &body).map_err(|e| format!("write {} failed: {e}", p.display()))?;
        actions.push(HostAction {
            browser: t.label.into(),
            path: path_s,
            detail: if existed { "updated" } else { "installed" }.into(),
        });
    }
    Ok(actions)
}

pub fn uninstall_native_host(
    browser_filter: Option<&str>,
    dry_run: bool,
) -> Result<Vec<HostAction>, String> {
    let targets = browser_host_targets();
    let mut actions = Vec::new();
    for t in &targets {
        if let Some(name) = browser_filter {
            if name != "all" && !t.id.eq_ignore_ascii_case(name) {
                continue;
            }
        }
        if !t.manifest_path.is_file() {
            continue;
        }
        let path_s = t.manifest_path.display().to_string();
        if dry_run {
            actions.push(HostAction {
                browser: t.label.into(),
                path: path_s,
                detail: "would remove".into(),
            });
        } else {
            fs::remove_file(&t.manifest_path)
                .map_err(|e| format!("remove {} failed: {e}", t.manifest_path.display()))?;
            actions.push(HostAction {
                browser: t.label.into(),
                path: path_s,
                detail: "removed".into(),
            });
        }
    }
    Ok(actions)
}
