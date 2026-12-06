use aho_corasick::{AhoCorasick, AhoCorasickBuilder};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_TOOL_OUTPUT_BYTES: usize = 2048;
pub const MAX_MESSAGE_BYTES: usize = 32 * 1024;
pub const MAX_ARTIFACT_BYTES: usize = 32 * 1024;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct UserConfig {
    pub db_path: Option<PathBuf>,
    pub t3_db_path: Option<PathBuf>,
    #[serde(default)]
    pub codex_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub antigravity_brain_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub claude_projects_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub browser_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub disabled_harnesses: Vec<String>,
}

impl UserConfig {
    pub fn load_default() -> Result<Self, String> {
        Self::load_from(&default_config_path())
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str(&raw)
                .map_err(|e| format!("invalid config file {}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("failed to read config {}: {e}", path.display())),
        }
    }

    pub fn is_disabled(&self, harness: &str) -> bool {
        self.disabled_harnesses.iter().any(|h| h.eq_ignore_ascii_case(harness))
    }
}

pub fn home_dir() -> PathBuf {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(h) = std::env::var_os(key).filter(|v| !v.is_empty()) {
            return PathBuf::from(h);
        }
    }
    if let (Some(mut d), Some(p)) = (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH")) {
        d.push(p);
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    PathBuf::from(".")
}

pub fn default_data_dir() -> PathBuf {
    home_dir().join(".mathaka")
}

pub fn default_browser_dir() -> PathBuf {
    std::env::var("MATHAKA_BROWSER_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| expand_tilde(Path::new(s.trim())))
        .unwrap_or_else(|| default_data_dir().join("browser"))
}

pub fn default_config_path() -> PathBuf {
    std::env::var("MATHAKA_CONFIG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| expand_tilde(Path::new(s.trim())))
        .unwrap_or_else(|| default_data_dir().join("config.json"))
}

pub fn expand_tilde(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        home_dir().join(rest)
    } else if s == "~" {
        home_dir()
    } else {
        p.to_path_buf()
    }
}

pub fn resolved_bin_path() -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(s) = exe.to_str() {
            if !s.contains("target/debug") && !s.contains("target\\debug") {
                return s.to_string();
            }
        }
    }
    let name = if cfg!(windows) { "mathaka.exe" } else { "mathaka" };
    home_dir().join(".local").join("bin").join(name).to_string_lossy().into_owned()
}

pub fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn now_millis() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub fn parse_iso8601_secs(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    if !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let d2 = |i: usize| -> Option<i64> {
        if !b[i].is_ascii_digit() || !b[i + 1].is_ascii_digit() {
            return None;
        }
        Some(((b[i] - b'0') * 10 + (b[i + 1] - b'0')) as i64)
    };
    let y = d2(0)? * 100 + d2(2)?;
    let (m, d, hh, mm, ss) = (d2(5)?, d2(8)?, d2(11)?, d2(14)?, d2(17)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let ya = if m <= 2 { y - 1 } else { y };
    let era = if ya >= 0 { ya } else { ya - 399 } / 400;
    let yoe = ya - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * mp + 2) / 5 + d - 719_469;
    let mut total = days * 86_400 + hh * 3_600 + mm * 60 + ss;

    let mut i = 19;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < b.len() && matches!(b[i], b'+' | b'-') {
        let sign = if b[i] == b'+' { 1 } else { -1 };
        i += 1;
        if i + 2 <= b.len() {
            let oh = d2(i)?;
            i += 2 + usize::from(i + 2 < b.len() && b[i + 2] == b':');
            let om = if i + 2 <= b.len() { d2(i)? } else { 0 };
            total -= sign * (oh * 3600 + om * 60);
        }
    }
    Some(total)
}

pub fn normalize_role(role: &str) -> &'static str {
    match role {
        "user" | "USER" | "USER_INPUT" | "USER_EXPLICIT" | "human" => "user",
        "assistant" | "ASSISTANT" | "MODEL" | "PLANNER_RESPONSE" | "agent" => "assistant",
        "tool" | "TOOL" | "function" | "command" => "tool",
        "plan" | "artifact" => "plan",
        _ => "system",
    }
}

/// Content identity used to spot the same turn mirrored by another harness.
/// Deliberately position-free so it is identical no matter which sync slice saw the turn.
pub fn cross_harness_key(role: &str, content: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(normalize_role(role).as_bytes());
    h.update(&[0]);
    let mut started = false;
    for chunk in content.as_bytes().split(|&b| b.is_ascii_whitespace()) {
        if !chunk.is_empty() {
            if started {
                h.update(b" ");
            }
            h.update(chunk);
            started = true;
        }
    }
    *h.finalize().as_bytes()
}

/// Row identity: `(harness, session, stable source position, ts, content)`. The position is a
/// JSONL line byte offset or a T3 rowid, so replaying any slice of a source is idempotent while
/// an in-place rewrite with a new timestamp produces a distinct row.
pub fn event_content_hash(
    harness: &str,
    session_id: &str,
    stable_pos: i64,
    ts: i64,
    cross_key: &[u8; 32],
) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(harness.as_bytes());
    h.update(&[0]);
    h.update(session_id.as_bytes());
    h.update(&[0]);
    h.update(&stable_pos.to_le_bytes());
    h.update(&ts.to_le_bytes());
    h.update(cross_key);
    *h.finalize().as_bytes()
}

pub fn redact_secrets<'a>(input: &'a str) -> Cow<'a, str> {
    static SCRUBBER: OnceLock<(AhoCorasick, Vec<(Regex, &'static str)>)> = OnceLock::new();
    let (ac, patterns) = SCRUBBER.get_or_init(|| {
        let ac = AhoCorasickBuilder::new()
            .ascii_case_insensitive(true)
            .build([
                "sk-", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_", "akia", "asia",
                "aiza", "bearer", "private key", "xoxb-", "xoxp-", "xoxa-", "xoxs-", "api_key",
                "api-key", "apikey", "secret_key", "secret-key", "access_token", "access-token",
                "secret_access_key", "auth_token", "auth-token", "client_secret", "client-secret",
                "password", "passwd", "eyj",
            ])
            .expect("valid triggers");
        let pats = [
            (r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)", "[REDACTED]"),
            (r"\bsk-(?:proj-|ant-[a-z0-9-]+-)?[A-Za-z0-9_-]{16,}\b", "[REDACTED]"),
            (r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b", "[REDACTED]"),
            (r"\bgithub_pat_[A-Za-z0-9_]{20,}\b", "[REDACTED]"),
            (r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", "[REDACTED]"),
            (r"\bAIza[0-9A-Za-z_-]{25,}\b", "[REDACTED]"),
            (r"\bxox[bpas]-[A-Za-z0-9-]{16,}\b", "[REDACTED]"),
            (r"(?i)\b(Bearer\s+)[A-Za-z0-9._~+/=-]{12,}", "${1}[REDACTED]"),
            (r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b", "[REDACTED]"),
            // Key/value credentials in env, YAML, TOML, and JSON (including escaped JSON):
            // `api_key=v`, `api_key: v`, `"api_key": "v"`, `\"api_key\": \"v\"`.
            (
                r#"(?i)\b([a-z0-9_-]*(?:api[_-]?key|secret[_-]?key|access[_-]?token|secret[_-]access[_-]key|auth[_-]?token|client[_-]secret|password|passwd))((?:\\?['"])?\s*[:=]\s*(?:\\?['"])?)([^\s'"`\\,;{}]{6,})"#,
                "${1}${2}[REDACTED]",
            ),
        ]
        .into_iter()
        .map(|(p, r)| (Regex::new(p).unwrap(), r))
        .collect();
        (ac, pats)
    });
    if !ac.is_match(input) {
        return Cow::Borrowed(input);
    }
    let mut cur = Cow::Borrowed(input);
    for (re, rep) in patterns {
        if let Cow::Owned(next) = re.replace_all(&cur, *rep) {
            cur = Cow::Owned(next);
        }
    }
    cur
}

pub fn strip_base64_uris<'a>(input: &'a str) -> Cow<'a, str> {
    if !input.contains("base64,") {
        return Cow::Borrowed(input);
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"data:[a-zA-Z0-9.+/-]+;base64,[A-Za-z0-9+/=\s]{64,}").unwrap())
        .replace_all(input, "[base64 omitted]")
}

pub fn unwrap_user_prompt(raw: &str) -> &str {
    let s = raw.trim();
    for (open, close, last) in [("<user_request>", "</user_request>", false), ("<USER_REQUEST>", "</USER_REQUEST>", true)] {
        if let Some(start) = s.find(open) {
            let after = &s[start + open.len()..];
            if let Some(e) = if last { after.rfind(close) } else { after.find(close) } {
                let inner = after[..e].trim();
                if !inner.is_empty() {
                    return inner;
                }
            }
        }
    }
    s
}

pub fn is_codex_boilerplate(text: &str) -> bool {
    let t = text.trim_start();
    [
        "# AGENTS.md instructions", "<environment_context>", "<INSTRUCTIONS>",
        "<permissions instructions>", "<collaboration_mode>", "<skills_instructions>",
    ]
    .iter()
    .any(|p| t.starts_with(p))
}

#[inline]
pub fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut i = max_bytes.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[inline]
pub fn ceil_char_boundary(s: &str, start: usize) -> usize {
    let mut i = start.min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Sanitize and redact secrets BEFORE clipping so trailing secret delimiters are never cut off.
pub fn sanitize_message(raw: &str, max_bytes: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let no_b64 = strip_base64_uris(trimmed);
    let red = redact_secrets(no_b64.trim());
    let s = red.trim();
    if s.is_empty() {
        return None;
    }
    if s.len() <= max_bytes {
        Some(s.to_string())
    } else {
        Some(format!("{}\n...[truncated]", &s[..floor_char_boundary(s, max_bytes)]))
    }
}

pub fn sanitize_tool_output(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || (trimmed.starts_with("Created At:") && trimmed.len() < 160 && !trimmed.contains("Error"))
    {
        return None;
    }
    let no_b64 = strip_base64_uris(trimmed);
    let red = redact_secrets(no_b64.as_ref());
    let s = red.as_ref();
    if s.len() <= MAX_TOOL_OUTPUT_BYTES {
        return Some(s.to_string());
    }
    static ERR_AC: OnceLock<AhoCorasick> = OnceLock::new();
    let ac = ERR_AC.get_or_init(|| {
        AhoCorasickBuilder::new()
            .ascii_case_insensitive(true)
            .build(["error:", "error[", "panic", "panicked", "traceback", "exception", "failed", "fatal:", "exit code", "diff --git"])
            .unwrap()
    });
    let tail_ok = ac.is_match(&s[ceil_char_boundary(s, s.len().saturating_sub(2048))..]);
    let head_ok = ac.is_match(&s[..floor_char_boundary(s, 512)]);
    if tail_ok || head_ok {
        let head = &s[..floor_char_boundary(s, 480)];
        let tail = &s[ceil_char_boundary(s, s.len().saturating_sub(1500))..];
        Some(format!("{head}\n...[truncated]...\n{tail}"))
    } else if s.len() > 16 * 1024 {
        Some(format!("{}\n...[truncated large output]", &s[..floor_char_boundary(s, 512)]))
    } else {
        Some(format!("{}\n...[truncated]", &s[..floor_char_boundary(s, MAX_TOOL_OUTPUT_BYTES)]))
    }
}

#[derive(Default)]
pub struct RepoResolver {
    home_dir: PathBuf,
    cache: HashMap<PathBuf, Option<(String, String)>>,
}

impl RepoResolver {
    pub fn new() -> Self {
        Self { home_dir: home_dir(), cache: HashMap::with_capacity(64) }
    }

    pub fn resolve_path(&mut self, raw: &str) -> Option<(String, String)> {
        let cleaned = raw.trim().trim_end_matches(['\\', '"', '\'', ')', ']', '>', ',', ';']);
        let b = cleaned.as_bytes();
        let abs = cleaned.starts_with('/')
            || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'));
        let norm = cleaned.replace('\\', "/");
        let ignored = ["/.gemini/", "/.t3/userdata/", "/.codex/", "/.claude/", "/.cargo/", "/.rustup/", "/.mathaka/", "/.agent-memory/"]
            .iter()
            .any(|m| norm.contains(m))
            || ["/tmp/", "/var/", "/private/var/", "/System/", "/Library/"].iter().any(|m| norm.starts_with(m));
        if cleaned.is_empty() || !abs || ignored {
            return None;
        }
        let p = Path::new(cleaned);
        let start = if p.is_file() || p.extension().is_some() { p.parent().unwrap_or(p) } else { p };
        if let Some(hit) = self.cache.get(start) {
            return hit.clone();
        }
        let (mut cur, mut visited, mut found) = (Some(start), Vec::new(), None);
        while let Some(dir) = cur {
            if let Some(hit) = self.cache.get(dir) {
                found = hit.clone();
                break;
            }
            if dir == self.home_dir.as_path() || dir.parent().is_none() {
                break;
            }
            visited.push(dir.to_path_buf());
            if dir.join(".git").exists() {
                if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
                    found = Some((name.to_string(), dir.to_string_lossy().into_owned()));
                    break;
                }
            }
            cur = dir.parent();
        }
        if found.is_none() {
            for marker in ["/.t3/projects/", "/DEV/", "/dev/", "/projects/", "/src/", "/repos/"] {
                if let Some(idx) = norm.find(marker) {
                    let repo = norm[idx + marker.len()..].split('/').next().unwrap_or("").trim();
                    if !repo.is_empty() && !repo.starts_with('.') {
                        found = Some((repo.to_string(), format!("{}{repo}", &norm[..idx + marker.len()])));
                        break;
                    }
                }
            }
        }
        for d in visited {
            self.cache.insert(d, found.clone());
        }
        self.cache.insert(start.to_path_buf(), found.clone());
        found
    }

    pub fn infer_from_text(&mut self, text: &str) -> Option<(String, String)> {
        static RE: OnceLock<Regex> = OnceLock::new();
        let re = RE.get_or_init(|| {
            Regex::new(r"(?:/(?:Users|home|workspace|srv|opt)/[A-Za-z0-9._/@+-]+|[A-Za-z]:[\\/][A-Za-z0-9._\\/@+-]+)").unwrap()
        });
        re.find_iter(text).take(32).find_map(|m| self.resolve_path(m.as_str()))
    }
}
