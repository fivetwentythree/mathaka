use mathaka::store::{SearchResponse, SqlResponse};
use mathaka::util::floor_char_boundary;
use serde_json::Value;
use std::io::IsTerminal;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Copy)]
pub struct Theme {
    pub color: bool,
    pub width: usize,
}

impl Theme {
    pub fn detect() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some();
        let force_color = std::env::var("FORCE_COLOR")
            .or_else(|_| std::env::var("CLICOLOR_FORCE"))
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false);
        let dumb = std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false);
        let color = !no_color && !dumb && (force_color || std::io::stdout().is_terminal());
        let width = std::env::var("COLUMNS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&w| w >= 40)
            .unwrap_or(96);
        Self { color, width }
    }

    pub fn is_tty() -> bool {
        std::io::stdout().is_terminal()
    }

    pub fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }

    pub fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }

    pub fn cyan(&self, s: &str) -> String {
        self.paint("36", s)
    }

    pub fn bold_cyan(&self, s: &str) -> String {
        self.paint("1;36", s)
    }

    pub fn bold_green(&self, s: &str) -> String {
        self.paint("1;32", s)
    }

    pub fn yellow(&self, s: &str) -> String {
        self.paint("33", s)
    }

    pub fn bold_yellow(&self, s: &str) -> String {
        self.paint("1;33", s)
    }

    pub fn harness(&self, name: &str) -> String {
        let code = match name {
            "t3" => "1;36",
            "codex" => "1;32",
            "antigravity" => "1;35",
            "claude" => "1;33",
            "gemini_web" => "1;34",
            _ => "1;37",
        };
        self.paint(code, name)
    }

    pub fn role(&self, name: &str) -> String {
        let code = match name {
            "user" => "32",
            "assistant" => "36",
            "plan" => "35",
            _ => "2",
        };
        self.paint(code, name)
    }
}

pub fn render_search(
    resp: &SearchResponse,
    raw_query: &str,
    repo_filter: Option<&str>,
    harness_filter: Option<&str>,
    show_prefix: &str,
    theme: Theme,
) -> String {
    let mut out = String::new();
    let mut filters = String::new();
    if let Some(r) = repo_filter {
        filters.push_str(&format!(" {} {}", theme.dim("in"), theme.bold(r)));
    }
    if let Some(h) = harness_filter {
        filters.push_str(&format!(" {} {}", theme.dim("from"), theme.harness(h)));
    }

    if resp.count == 0 {
        out.push_str(&format!(
            "{} {} {}{}  {}\n",
            theme.dim("No hits"),
            theme.dim("for"),
            theme.bold_cyan(&format!("\"{raw_query}\"")),
            filters,
            theme.dim(&format!("{:.2} ms", resp.elapsed_ms)),
        ));
        out.push_str(&format!("\n{}\n", theme.bold("Try:")));
        out.push_str(&format!(
            "  {} {}\n",
            theme.dim("•"),
            "fewer or broader words, or a prefix like `mathaka search 'sql*'`"
        ));
        if repo_filter.is_some() || harness_filter.is_some() {
            out.push_str(&format!(
                "  {} {}\n",
                theme.dim("•"),
                "drop the --repo / --harness filters to widen the search"
            ));
        }
        out.push_str(&format!(
            "  {} {}\n",
            theme.dim("•"),
            "`mathaka sync` if you just finished a session"
        ));
        out.push_str(&format!(
            "  {} {}\n",
            theme.dim("•"),
            "`mathaka stats` to see which harnesses and repos are indexed"
        ));
        return out;
    }

    let noun = if resp.count == 1 { "hit" } else { "hits" };
    let count_label = theme.bold(&format!("{} {noun}", resp.count));
    let trunc = if resp.truncated {
        format!("  {}", theme.yellow("(more matches — refine query or raise --limit)"))
    } else {
        String::new()
    };
    out.push_str(&format!(
        "{count_label} {} {}{}  {}{trunc}\n",
        theme.dim("for"),
        theme.bold_cyan(&format!("\"{raw_query}\"")),
        filters,
        theme.dim(&format!("· {:.2} ms", resp.elapsed_ms)),
    ));

    let terms = extract_query_terms(raw_query);
    let now = now_unix_secs();
    let idx_w = resp.hits.len().to_string().len();
    let gutter = format!("{} {} ", " ".repeat(idx_w + 1), theme.dim("│"));
    let body_width = theme.width.saturating_sub(idx_w + 4).clamp(52, 92);

    for (idx, h) in resp.hits.iter().enumerate() {
        out.push('\n');
        let num = theme.dim(&format!("{:>idx_w$}", idx + 1));
        let source = match h.repo.as_deref().filter(|r| !r.is_empty()) {
            Some(repo) => format!("{} {} {}", theme.harness(&h.harness), theme.dim("/"), theme.bold(repo)),
            None => theme.harness(&h.harness),
        };
        let sid = &h.session_id[..floor_char_boundary(&h.session_id, 12)];
        let age = format_relative_time(h.ts, now);
        out.push_str(&format!(
            "{num}  {source}  {}  {}  {}\n",
            theme.role(&h.role),
            theme.dim(&age),
            theme.dim(&format!("· {sid} #{}", h.seq)),
        ));

        let collapsed = collapse_ws(&safe_text(&h.snippet));
        let unwrapped = if theme.color {
            unwrap_snippet_marker(&collapsed, &terms)
        } else {
            collapsed
        };
        for line in wrap_words(&unwrapped, body_width) {
            let styled = if theme.color {
                highlight_terms(&line, &terms, &theme)
            } else {
                line
            };
            out.push_str(&gutter);
            out.push_str(&styled);
            out.push('\n');
        }
        // Copyable even on a custom --db: the prefix is exactly what this invocation used.
        out.push_str(&format!(
            "{gutter}{} {show_prefix} show {}\n",
            theme.dim("↳"),
            h.id
        ));
    }
    out
}

pub fn render_show(resp: &SqlResponse, target_id: i64, theme: Theme) -> String {
    let (Some(ci_id), Some(ci_sid), Some(ci_seq), Some(ci_h), Some(ci_repo), Some(ci_ts), Some(ci_role), Some(ci_kind), Some(ci_content)) = (
        col_index(resp, "id"),
        col_index(resp, "session_id"),
        col_index(resp, "seq"),
        col_index(resp, "harness"),
        col_index(resp, "repo"),
        col_index(resp, "ts"),
        col_index(resp, "role"),
        col_index(resp, "kind"),
        col_index(resp, "content"),
    ) else {
        return String::new();
    };

    struct Turn {
        id: i64,
        session_id: String,
        seq: i64,
        harness: String,
        repo: Option<String>,
        ts: i64,
        role: String,
        kind: String,
        content: String,
    }
    let mut turns = Vec::with_capacity(resp.rows.len());
    for row in &resp.rows {
        turns.push(Turn {
            id: value_i64(row.get(ci_id)),
            session_id: value_str(row.get(ci_sid)),
            seq: value_i64(row.get(ci_seq)),
            harness: value_str(row.get(ci_h)),
            repo: value_opt_str(row.get(ci_repo)),
            ts: value_i64(row.get(ci_ts)),
            role: value_str(row.get(ci_role)),
            kind: value_str(row.get(ci_kind)),
            content: value_str(row.get(ci_content)),
        });
    }
    if !turns.iter().any(|t| t.id == target_id) {
        return String::new();
    }
    // The query returns nearest-first so a size cap can never drop the matched event; display
    // the surviving turns in conversation order instead.
    turns.sort_by_key(|t| (t.seq, t.id));
    let hit = turns.iter().find(|t| t.id == target_id).expect("checked above");

    let mut out = String::new();
    let source = match hit.repo.as_deref().filter(|r| !r.is_empty()) {
        Some(repo) => format!(
            "{} {} {}",
            theme.harness(&hit.harness),
            theme.dim("/"),
            theme.bold(repo)
        ),
        None => theme.harness(&hit.harness),
    };
    out.push_str(&format!(
        "{}  {}  {}\n",
        theme.bold(&format!("Event {}", hit.id)),
        source,
        theme.role(&hit.role),
    ));
    let sid = &hit.session_id[..floor_char_boundary(&hit.session_id, 12)];
    out.push_str(&format!(
        "  {}\n",
        theme.dim(&format!(
            "session {sid} · turn #{} · {} · {}",
            hit.seq,
            hit.kind,
            format_relative_time(hit.ts, now_unix_secs())
        ))
    ));

    out.push_str(&format!("\n{}\n", theme.bold("Context")));
    let body_width = theme.width.saturating_sub(6).max(40);
    for (idx, t) in turns.iter().enumerate() {
        let matched = t.id == target_id;
        let marker = if matched {
            theme.bold_yellow("▶")
        } else {
            theme.dim("·")
        };
        let tag = if matched {
            format!("  {}", theme.bold_yellow("matched event"))
        } else {
            String::new()
        };
        out.push_str(&format!(
            "{marker} {} {}  {}{tag}\n",
            theme.dim(&format!("#{:<4}", t.seq)),
            theme.role(&t.role),
            theme.dim(&format!("id {}", t.id)),
        ));
        for raw_line in safe_text(&t.content).split('\n') {
            let line = raw_line.replace('\t', "    ");
            if line.trim().is_empty() {
                out.push('\n');
                continue;
            }
            for wrapped in wrap_words(&line, body_width) {
                out.push_str("    ");
                out.push_str(&wrapped);
                out.push('\n');
            }
        }
        if idx + 1 < turns.len() {
            out.push('\n');
        }
    }
    if resp.truncated {
        out.push_str(&format!(
            "\n{}\n",
            theme.dim("(context truncated by the read-only size limit)")
        ));
    }
    out
}

fn col_index(resp: &SqlResponse, name: &str) -> Option<usize> {
    resp.columns.iter().position(|c| c == name)
}

fn value_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        _ => 0,
    }
}

fn value_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn value_opt_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// Keep terminal control sequences and other control bytes out of rendered memory text.
fn safe_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI: parameters/intermediates up to a final byte in @..~
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC: consume until BEL or ST (ESC \).
                    while let Some(n) = chars.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => {}
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

pub fn render_stats(
    db_path: &Path,
    db_mb: f64,
    by_harness: &[(String, i64, i64)],
    top_repos: &[(String, i64)],
    theme: Theme,
) -> String {
    let mut out = String::new();
    let total_events: i64 = by_harness.iter().map(|(_, e, _)| *e).sum();
    let total_sessions: i64 = by_harness.iter().map(|(_, _, s)| *s).sum();

    out.push_str(&format!(
        "{}  {}\n",
        theme.bold("Mathaka Memory"),
        theme.dim(&format!("{} · {db_mb:.2} MB", db_path.display())),
    ));
    out.push_str(&format!(
        "{} {}  {} {}\n",
        theme.bold_cyan(&fmt_num(total_events)),
        theme.dim("events"),
        theme.bold_cyan(&fmt_num(total_sessions)),
        theme.dim("sessions"),
    ));

    if !by_harness.is_empty() {
        out.push_str(&format!("\n{}\n", theme.bold("By Harness")));
        let name_w = by_harness.iter().map(|(h, _, _)| h.len()).max().unwrap_or(10).max(10);
        let max_ev = by_harness.iter().map(|(_, e, _)| *e).max().unwrap_or(1).max(1);
        let ev_w = by_harness.iter().map(|(_, e, _)| fmt_num(*e).len()).max().unwrap_or(1).max(6);
        let se_w = by_harness.iter().map(|(_, _, s)| fmt_num(*s).len()).max().unwrap_or(1).max(3);
        for (h, ev, se) in by_harness {
            let bar = render_bar(*ev, max_ev, 18, theme);
            let pad = " ".repeat(name_w.saturating_sub(h.len()));
            out.push_str(&format!(
                "  {}{pad}  {:>ev_w$} {}  {:>se_w$} {}  {bar}\n",
                theme.harness(h),
                fmt_num(*ev),
                theme.dim("events"),
                fmt_num(*se),
                theme.dim("sessions"),
            ));
        }
    }

    if !top_repos.is_empty() {
        out.push_str(&format!("\n{}\n", theme.bold("Top Repos")));
        let name_w = top_repos
            .iter()
            .map(|(r, _)| r.chars().count())
            .max()
            .unwrap_or(10)
            .clamp(10, 30);
        let max_ev = top_repos.iter().map(|(_, e)| *e).max().unwrap_or(1).max(1);
        let ev_w = top_repos.iter().map(|(_, e)| fmt_num(*e).len()).max().unwrap_or(1).max(6);
        for (r, ev) in top_repos {
            let label = truncate_chars(r, name_w);
            let styled_label = if r == "<unattributed>" {
                theme.dim(&format!("{label:<name_w$}"))
            } else {
                format!("{label:<name_w$}")
            };
            let bar = render_bar(*ev, max_ev, 18, theme);
            out.push_str(&format!(
                "  {styled_label}  {:>ev_w$}  {bar}\n",
                fmt_num(*ev),
            ));
        }
    }
    out
}

pub fn render_sql_table(resp: &SqlResponse, theme: Theme) -> String {
    let mut out = String::new();
    if resp.columns.is_empty() {
        out.push_str(&format!(
            "{} {}\n",
            theme.dim("0 rows"),
            theme.dim(&format!("· {:.2} ms", resp.elapsed_ms)),
        ));
        return out;
    }

    let max_cell = 56usize;
    let formatted_rows: Vec<Vec<(String, bool)>> = resp
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|v| match v {
                    Value::Null => ("null".into(), false),
                    Value::Number(n) => (n.to_string(), true),
                    Value::Bool(b) => (b.to_string(), false),
                    Value::String(s) => (truncate_chars(&collapse_ws(s), max_cell), false),
                    other => (truncate_chars(&other.to_string(), max_cell), false),
                })
                .collect()
        })
        .collect();

    let mut widths: Vec<usize> = resp.columns.iter().map(|c| c.chars().count()).collect();
    for row in &formatted_rows {
        for (i, (cell, _)) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(i) {
                *w = (*w).max(cell.chars().count());
            }
        }
    }

    // Header
    for (i, col) in resp.columns.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        let w = widths[i];
        out.push_str(&theme.bold_cyan(&format!("{col:<w$}")));
    }
    out.push('\n');

    // Divider
    for (i, &w) in widths.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        out.push_str(&theme.dim(&"─".repeat(w)));
    }
    out.push('\n');

    // Rows
    for row in &formatted_rows {
        for (i, (cell, is_num)) in row.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            let w = widths[i];
            if *is_num {
                out.push_str(&format!("{cell:>w$}"));
            } else if cell == "null" {
                out.push_str(&theme.dim(&format!("{cell:<w$}")));
            } else {
                out.push_str(&format!("{cell:<w$}"));
            }
        }
        out.push('\n');
    }

    let noun = if resp.row_count == 1 { "row" } else { "rows" };
    let trunc = if resp.truncated {
        format!("  {}", theme.yellow("(truncated)"))
    } else {
        String::new()
    };
    out.push_str(&format!(
        "\n{}{trunc}\n",
        theme.dim(&format!("{} {noun} · {:.2} ms", resp.row_count, resp.elapsed_ms)),
    ));
    out
}

fn render_bar(value: i64, max: i64, width: usize, theme: Theme) -> String {
    let filled = if value <= 0 || max <= 0 {
        0
    } else {
        ((value as f64 / max as f64) * width as f64).round().clamp(1.0, width as f64) as usize
    };
    let empty = width.saturating_sub(filled);
    format!(
        "{}{}",
        theme.cyan(&"█".repeat(filled)),
        theme.dim(&"░".repeat(empty)),
    )
}

pub fn fmt_num(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn format_relative_time(ts: i64, now: i64) -> String {
    if ts <= 0 {
        return "unknown".into();
    }
    let delta = now.saturating_sub(ts);
    if (0..60).contains(&delta) {
        return "just now".into();
    }
    if (60..3_600).contains(&delta) {
        return format!("{}m ago", delta / 60);
    }
    if (3_600..86_400).contains(&delta) {
        return format!("{}h ago", delta / 3_600);
    }
    if (86_400..86_400 * 7).contains(&delta) {
        return format!("{}d ago", delta / 86_400);
    }
    let (y, m, d) = ymd_from_unix(ts);
    let (ny, _, _) = ymd_from_unix(now);
    if y == ny {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let mon = MONTHS.get((m as usize).saturating_sub(1)).copied().unwrap_or("???");
        format!("{mon} {d}")
    } else {
        format!("{y:04}-{m:02}-{d:02}")
    }
}

fn ymd_from_unix(ts: i64) -> (i64, u32, u32) {
    let z = ts.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

fn extract_query_terms(raw_query: &str) -> Vec<String> {
    let mut terms: Vec<String> = raw_query
        .split_whitespace()
        .map(|t| t.trim_matches(['"', '\'', '*', '(', ')']).to_ascii_lowercase())
        .filter(|t| !t.is_empty() && !matches!(t.as_str(), "and" | "or" | "not" | "near"))
        .collect();
    terms.sort_by_key(|b| std::cmp::Reverse(b.len()));
    terms.dedup();
    terms
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Strip the single `[term]` bracket marker inserted by `make_snippet` when its inner text matches
/// one of the search terms, preserving genuine brackets like `[Sri Lankan Joke]` or `[1]`.
fn unwrap_snippet_marker(s: &str, terms: &[String]) -> String {
    if terms.is_empty() {
        return s.to_string();
    }
    let lower = s.to_ascii_lowercase();
    for term in terms {
        let needle = format!("[{term}]");
        if let Some(pos) = lower.find(&needle) {
            let end = pos + needle.len();
            if s.is_char_boundary(pos) && s.is_char_boundary(end) {
                let inner = &s[pos + 1..end - 1];
                let mut out = String::with_capacity(s.len() - 2);
                out.push_str(&s[..pos]);
                out.push_str(inner);
                out.push_str(&s[end..]);
                return out;
            }
        }
    }
    s.to_string()
}

fn wrap_words(s: &str, max_width: usize) -> Vec<String> {
    if s.is_empty() {
        return vec![String::new()];
    }
    let width = max_width.max(20);
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;

    for word in s.split(' ') {
        let wlen = word.chars().count();
        if cur_len == 0 {
            if wlen <= width {
                cur.push_str(word);
                cur_len = wlen;
            } else {
                // Hard-wrap a single overlong token (e.g. a long URL) on char boundaries.
                let mut chunk = String::new();
                let mut clen = 0;
                for ch in word.chars() {
                    if clen >= width {
                        lines.push(std::mem::take(&mut chunk));
                        clen = 0;
                    }
                    chunk.push(ch);
                    clen += 1;
                }
                cur = chunk;
                cur_len = clen;
            }
        } else if cur_len + 1 + wlen <= width {
            cur.push(' ');
            cur.push_str(word);
            cur_len += 1 + wlen;
        } else {
            lines.push(std::mem::take(&mut cur));
            if wlen <= width {
                cur.push_str(word);
                cur_len = wlen;
            } else {
                let mut chunk = String::new();
                let mut clen = 0;
                for ch in word.chars() {
                    if clen >= width {
                        lines.push(std::mem::take(&mut chunk));
                        clen = 0;
                    }
                    chunk.push(ch);
                    clen += 1;
                }
                cur = chunk;
                cur_len = clen;
            }
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

fn highlight_terms(line: &str, terms: &[String], theme: &Theme) -> String {
    if !theme.color || terms.is_empty() || line.is_empty() {
        return line.to_string();
    }
    let lower = line.to_ascii_lowercase();
    if lower.len() != line.len() {
        // Non-ASCII case folding changed byte length; skip highlighting safely.
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len() + 32);
    let mut i = 0;
    while i < line.len() {
        let matched = terms.iter().find(|t| {
            let end = i + t.len();
            end <= lower.len()
                && line.is_char_boundary(i)
                && line.is_char_boundary(end)
                && &lower[i..end] == t.as_str()
        });
        if let Some(t) = matched {
            let end = i + t.len();
            out.push_str(&theme.bold_yellow(&line[i..end]));
            i = end;
        } else if let Some(ch) = line[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_dates_and_relative_times() {
        assert_eq!(ymd_from_unix(0), (1970, 1, 1));
        assert_eq!(ymd_from_unix(1709164800), (2024, 2, 29));
        assert_eq!(ymd_from_unix(1773733895), (2026, 3, 17));
        let now = 1796549200; // 2026-12-06
        assert_eq!(format_relative_time(now - 10, now), "just now");
        assert_eq!(format_relative_time(now - 180, now), "3m ago");
        assert_eq!(format_relative_time(now - 7200, now), "2h ago");
        assert_eq!(format_relative_time(now - 86400 * 3, now), "3d ago");
        assert_eq!(format_relative_time(1773733895, now), "Mar 17");
        assert_eq!(format_relative_time(1709164800, now), "2024-02-29");
    }

    #[test]
    fn unwraps_only_matched_snippet_bracket_and_highlights() {
        let terms = extract_query_terms("joke");
        let unwrapped = unwrap_snippet_marker("[Sri Lankan [Joke]] What did the tourist say?", &terms);
        assert_eq!(unwrapped, "[Sri Lankan Joke] What did the tourist say?");

        let theme = Theme { color: true, width: 80 };
        let hi = highlight_terms(&unwrapped, &terms, &theme);
        assert!(hi.contains("[Sri Lankan \x1b[1;33mJoke\x1b[0m]"));
    }

    #[test]
    fn wraps_words_without_splitting_normal_words() {
        let lines = wrap_words("What did the tourist say when it was time to leave Sri Lanka?", 24);
        assert_eq!(
            lines,
            vec![
                "What did the tourist say",
                "when it was time to",
                "leave Sri Lanka?",
            ]
        );
    }

    #[test]
    fn formats_numbers_with_commas() {
        assert_eq!(fmt_num(0), "0");
        assert_eq!(fmt_num(999), "999");
        assert_eq!(fmt_num(1000), "1,000");
        assert_eq!(fmt_num(1234567), "1,234,567");
    }
}
